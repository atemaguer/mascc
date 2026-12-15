//! Conformance: what a host system needs of the sync (spec/distributed.md §5, §11; SuperTag's requests M3–M9): a landing
//! recorded before its commit is here, `--refs-in` as a git directory and bundles that never carry the remote's
//! history, the store made at its first use under `MASCC_STORE`, hooks that never sync on their own, `sync adopt`,
//! `sync remote-id`, and `findings --all --hosts`. Hosts here are state directories with their own `MASCC_MACHINE`,
//! each with a bare repository cloned from one bare remote.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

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

/// A host: its state directory and machine (`name`), a bare repository of its own cloned from the remote, under
/// `<base>/<dir>`.
struct Host<'a> {
    sb: &'a Sandbox,
    name: String,
    dir: PathBuf,
    home: PathBuf,
    repo: PathBuf,
    extra: Vec<(String, String)>,
}

impl<'a> Host<'a> {
    fn new(sb: &'a Sandbox, remote: &Path, name: &str) -> Host<'a> {
        Host::at(sb, remote, name, &format!("host-{name}"))
    }

    fn at(sb: &'a Sandbox, remote: &Path, name: &str, dir: &str) -> Host<'a> {
        let d = sb.base.join(dir);
        let home = d.join(".mascc");
        fs::create_dir_all(&home).unwrap();
        let repo = d.join("repo.git");
        git(&sb.base, &["clone", "-q", "--bare", remote.s(), repo.s()]);
        let h = Host { sb, name: name.to_string(), dir: d, home, repo, extra: vec![] };
        let r = h.mascc(&["setup", "--no-hooks"]);
        assert_eq!(r.code, 0, "setup on {name}: {}{}", r.stdout, r.stderr);
        h
    }

    fn env(&self) -> Vec<(&str, &str)> {
        let mut v = vec![(env::HOME, self.home.s()), (env::MACHINE, self.name.as_str())];
        v.extend(self.extra.iter().map(|(k, x)| (k.as_str(), x.as_str())));
        v
    }

    fn mascc(&self, args: &[&str]) -> Run {
        self.sb.mascc_with(args, &self.repo, None, &self.env())
    }

    /// `mascc <args> --json`, which must succeed; its JSON.
    fn json(&self, args: &[&str]) -> Value {
        let mut a = args.to_vec();
        a.push("--json");
        let r = self.mascc(&a);
        assert_eq!(r.code, 0, "{a:?} on {}: {}{}", self.name, r.stdout, r.stderr);
        serde_json::from_str(&r.stdout).unwrap_or_else(|e| panic!("{a:?} --json ({e}): {}", r.stdout))
    }

    fn sync(&self, extra: &[&str]) -> Value {
        let mut args = vec!["sync", "--once"];
        args.extend(extra);
        self.json(&args)
    }

    /// A checkout of `base` attached for `task`: its directory and workspace id.
    fn attach(&self, dir: &str, base: &str, task: &str) -> (PathBuf, String) {
        let d = self.dir.join(dir);
        fs::create_dir_all(&d).unwrap();
        for (f, text) in FILES {
            self.sb.write_file(&d, f, text);
        }
        let r = self.mascc(&["workspace", "attach", d.s(), "--repo", self.repo.s(), "--base", base, "--task", task, "--agent", &self.name]);
        assert_eq!(r.code, 0, "attach on {}: {}{}", self.name, r.stdout, r.stderr);
        (d, r.stdout.trim().to_string())
    }

    fn agent(&self, session: &str, dir: &Path, id: &str, task: &str) -> ClaudeAgent<'a> {
        let mut a = ClaudeAgent::new(self.sb, session, dir)
            .env(env::HOME, self.home.s())
            .env(env::MACHINE, &self.name)
            .env("MASCC_REPO", self.repo.s())
            .env("MASCC_WORKSPACE", id)
            .env(env::AGENT, &self.name)
            .env(env::TASK, task)
            .env("MASCC_ANSWER", "full");
        for (k, v) in &self.extra {
            a = a.env(k, v);
        }
        a
    }

    fn state_dir(&self) -> PathBuf {
        let r = self.mascc(&["store", "path"]);
        assert_eq!(r.code, 0, "{}", r.stderr);
        PathBuf::from(r.stdout.trim()).parent().unwrap().to_path_buf()
    }

    fn sql(&self, query: &str) -> Vec<Value> {
        sql_at(&self.state_dir().join("state.db"), query)
    }
}

fn sql_at(db: &Path, query: &str) -> Vec<Value> {
    let db = rusqlite::Connection::open_with_flags(db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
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

/// The refs under `refs/mascc/` of a repository, by name.
fn mascc_refs(repo: &Path) -> Vec<(String, String)> {
    git(repo, &["for-each-ref", "--format=%(refname) %(objectname)", "refs/mascc/"]).lines().filter_map(|l| l.split_once(' ').map(|(a, b)| (a.to_string(), b.to_string()))).collect()
}

fn has_ref(repo: &Path, r: &str) -> bool {
    mascc_refs(repo).iter().any(|(n, _)| n == r)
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

/// The host pushes a `--refs-out` export into the remote (as `git push` would: the bundle's objects, then each ref).
fn push_export(remote: &Path, out: &Path) {
    let refs: Vec<Value> = serde_json::from_str::<Value>(&fs::read_to_string(out.join("refs.json")).unwrap()).unwrap().as_array().unwrap().clone();
    for u in &refs {
        let r = u["ref"].as_str().unwrap();
        match u["new"].as_str() {
            Some(n) => {
                git(remote, &["fetch", "-q", out.join("push.bundle").s(), r]);
                git(remote, &["update-ref", r, n]);
            }
            None => {
                git(remote, &["update-ref", "-d", r]);
            }
        }
    }
}

// ---------------------------------------------------------------- M3

/// `land --record <commit> --target <branch>` of a commit this host's repository lacks (the host landed the work on the
/// remote): the work is closed as landed in that commit at once; what the landing means for the other works waits for
/// the commit's objects, and is worked out by the first sync after they arrive. Without `--target` it is refused.
#[test]
fn land_record_of_a_commit_the_store_lacks_closes_the_work_and_its_effects_follow_the_objects() {
    let (sb, remote, base) = world();
    let ha = Host::new(&sb, &remote, "ha");
    let (da, ida) = ha.attach("attempt-a", &base, "t/alice");
    let (db_, idb) = ha.attach("attempt-b", &base, "t/bob");
    let alice = ha.agent("s-alice", &da, &ida, "t/alice");
    let bob = ha.agent("s-bob", &db_, &idb, "t/bob");
    alice.start();
    alice.edit("docs/notes.txt", "the rate is 100", "the rate is 101");
    bob.start();
    bob.edit("docs/notes.txt", "the rate is 100", "the rate is 102");
    // Bob's warning about Alice's uncommitted line is delivered now; what follows is about her landing.
    bob.read("README.md");

    // The host lands Alice's work on the remote, from a checkout of its own: this host's repository lacks the commit.
    let elsewhere = sb.base.join("landing-checkout");
    git(&sb.base, &["clone", "-q", remote.s(), elsewhere.s()]);
    sb.write_file(&elsewhere, "docs/notes.txt", "rates\nthe rate is 101\nrefunds are negative\n");
    git(&elsewhere, &["commit", "-qam", "alice's work"]);
    git(&elsewhere, &["push", "-q", "origin", "main"]);
    let landed = git(&elsewhere, &["rev-parse", "HEAD"]);
    assert!(git_ok(&ha.repo, &["cat-file", "-e", &landed]).is_err(), "the host's repository lacks the commit");

    let r = ha.mascc(&["land", "--record", &landed, "--task", "t/alice"]);
    assert_eq!(r.code, 2, "an unknown commit without --target: {}{}", r.stdout, r.stderr);
    assert!(r.stderr.contains("--target"), "{}", r.stderr);
    let r = ha.json(&["land", "--record", &landed, "--task", "t/alice", "--target", "main"]);
    assert_eq!(r["result"], "landed", "{r:#}");
    assert_eq!(r["pending"], true, "{r:#}");
    assert_eq!(r["commit"], landed.as_str());
    let work = ha.sql("SELECT status FROM txn WHERE task_key = 't/alice'");
    assert_eq!(work[0]["status"], "committed", "the work is closed at once");
    let rec = ha.sql("SELECT candidate, target_tip FROM commit_rec WHERE result = 'landed'");
    assert_eq!(rec[0]["candidate"], landed.as_str(), "{rec:?}");
    assert!(rec[0]["target_tip"].is_null(), "its first parent is not known yet: {rec:?}");
    let bob_feed = |h: &Host| -> Vec<Value> { h.json(&["findings", "--task", "t/bob"])["warnings"].as_array().cloned().unwrap_or_default() };
    let before = bob_feed(&ha);
    // A sync before the objects arrive changes nothing.
    let s = ha.sync(&["--refs-out", sb.base.join("out-0").s(), "--remote-id", "r"]);
    assert_eq!(s["resolvedLandings"], 0, "{s:#}");

    // The objects arrive (the host fetches the target into its repository); the next sync works out the landing.
    git(&ha.repo, &["fetch", "-q", remote.s(), "main:main"]);
    let s = ha.sync(&["--refs-out", sb.base.join("out-1").s(), "--remote-id", "r"]);
    assert_eq!(s["resolvedLandings"], 1, "{s:#}");
    let rec = ha.sql("SELECT target_tip FROM commit_rec WHERE result = 'landed'");
    assert_eq!(rec[0]["target_tip"], base.as_str(), "the target's tip then: the commit's first parent");
    let after = bob_feed(&ha);
    assert!(before.is_empty(), "{before:#?}");
    assert!(after.iter().any(|w| w["path"] == "docs/notes.txt" && w["tier"] == "landed_over"), "Bob is told the landing changed his line: {after:#?}");
    let s = ha.sync(&["--refs-out", sb.base.join("out-2").s(), "--remote-id", "r"]);
    assert_eq!(s["resolvedLandings"], 0, "once: {s:#}");
}

/// One exchange of a host that moves the refs itself: `--refs-in` the remote (a git directory: its `refs/mascc/*` and
/// its branches), `--refs-out` pushed into the remote as `git push` would, then `--ack`. The sync's report.
fn exchange_via_host(h: &Host, remote: &Path, out: &str) -> Value {
    let out = h.sb.base.join(out);
    let r = h.sync(&["--refs-in", remote.s(), "--refs-out", out.s()]);
    if out.join("refs.json").is_file() {
        push_export(remote, &out);
        let a = h.mascc(&["sync", "--once", "--ack", out.s()]);
        assert_eq!(a.code, 0, "--ack on {}: {}{}", h.name, a.stdout, a.stderr);
    }
    r
}

/// Every ref of a repository with its value.
fn all_refs(repo: &Path) -> String {
    git(repo, &["for-each-ref", "--format=%(refname) %(objectname)"])
}

/// The host lands a work on the remote and records it (`land --record --target`); the hosts' repositories never get the
/// commit, nor does any of their refs move: the next exchange's `--refs-in` (a git directory with the remote's
/// branches) brings it into each store's object database and haves, and the landing is worked out from those: on the
/// landing host (its pending landing resolved) and on the other (another host's work over the landed lines is told it
/// landed over them).
#[test]
fn a_landing_recorded_on_one_host_is_worked_out_from_the_refs_in_heads_on_both_hosts() {
    let (sb, remote, base) = world();
    let (ha, hb) = (Host::new(&sb, &remote, "ha"), Host::new(&sb, &remote, "hb"));
    let (da, ida) = ha.attach("attempt-a", &base, "t/alice");
    let (db_, idb) = hb.attach("attempt-b", &base, "t/bob");
    let alice = ha.agent("s-alice", &da, &ida, "t/alice");
    let bob = hb.agent("s-bob", &db_, &idb, "t/bob");
    alice.start();
    alice.edit("docs/notes.txt", "the rate is 100", "the rate is 101");
    exchange_via_host(&ha, &remote, "a-1");
    bob.start();
    bob.edit("docs/notes.txt", "the rate is 100", "the rate is 102");
    bob.read("README.md");
    exchange_via_host(&hb, &remote, "b-1");
    exchange_via_host(&ha, &remote, "a-2");
    let bob_landed_over = || -> Vec<Value> {
        let v = hb.json(&["findings", "--task", "t/bob"])["warnings"].as_array().cloned().unwrap_or_default();
        v.into_iter().filter(|w| w["tier"] == "landed_over").collect()
    };
    assert!(bob_landed_over().is_empty(), "nothing has landed yet");

    // The host lands Alice's work on the remote, from a checkout of its own.
    let elsewhere = sb.base.join("landing-checkout");
    git(&sb.base, &["clone", "-q", remote.s(), elsewhere.s()]);
    sb.write_file(&elsewhere, "docs/notes.txt", "rates\nthe rate is 101\nrefunds are negative\n");
    git(&elsewhere, &["commit", "-qam", "alice's work"]);
    git(&elsewhere, &["push", "-q", "origin", "main"]);
    let landed = git(&elsewhere, &["rev-parse", "HEAD"]);
    let (refs_a, refs_b) = (all_refs(&ha.repo), all_refs(&hb.repo));

    let r = ha.json(&["land", "--record", &landed, "--task", "t/alice", "--target", "main"]);
    assert_eq!(r["pending"], true, "neither ha's repository nor its store has the commit yet: {r:#}");

    // ha's next exchange brings the remote's main into its store: the landing is worked out there.
    let s = exchange_via_host(&ha, &remote, "a-3");
    assert_eq!(s["resolvedLandings"], 1, "{s:#}");
    let rec = ha.sql("SELECT target_tip FROM commit_rec WHERE result = 'landed'");
    assert_eq!(rec[0]["target_tip"], base.as_str(), "the target's tip then: the commit's first parent");
    let s = exchange_via_host(&ha, &remote, "a-4");
    assert_eq!(s["resolvedLandings"], 0, "once: {s:#}");

    // hb's host hands it the remote's mascc refs alone first (a bundle and refs.json, no branches): ha's log says the
    // work landed, but the commit is not here; the landing waits for it.
    let only = sb.base.join("b-mascc-only");
    fs::create_dir_all(&only).unwrap();
    let theirs = mascc_refs(&remote);
    let names: Vec<&str> = theirs.iter().map(|(r, _)| r.as_str()).collect();
    let mut args = vec!["bundle", "create", "-q"];
    let bundle = only.join("in.bundle");
    args.push(bundle.s());
    args.extend(&names);
    git(&remote, &args);
    let refs: Vec<Value> = theirs.iter().map(|(r, v)| serde_json::json!({ "ref": r, "value": v })).collect();
    fs::write(only.join("refs.json"), serde_json::to_string(&refs).unwrap()).unwrap();
    let s = hb.sync(&["--refs-in", only.s()]);
    assert_eq!(s["applied"][0]["host"], "ha", "{s:#}");
    assert!(bob_landed_over().is_empty(), "the commit is not here yet");
    let pending = hb.sql("SELECT key FROM meta WHERE key LIKE 'landing_pending:%'");
    assert_eq!(pending.len(), 1, "{pending:?}");

    // hb's next exchange brings the remote's main: Bob is told it landed over his line.
    let s = exchange_via_host(&hb, &remote, "b-2");
    assert_eq!(s["resolvedLandings"], 1, "{s:#}");
    let told = bob_landed_over();
    assert!(told.iter().any(|w| w["path"] == "docs/notes.txt"), "Bob is told the landing changed his line: {told:#?}");

    // Neither repository got the commit, nor moved a ref.
    for (h, before) in [(&ha, &refs_a), (&hb, &refs_b)] {
        assert_eq!(&all_refs(&h.repo), before, "{}'s repository's refs are untouched", h.name);
        assert!(git_ok(&h.repo, &["cat-file", "-e", &landed]).is_err(), "{}'s repository never gets the commit", h.name);
    }
}

/// `land --record` of a commit the repository lacks but the store's object database has (a `--refs-in` brought the
/// remote's branch after the host landed on it) is worked out at once: not pending, its first parent as the target's
/// tip then, and the other works told.
#[test]
fn land_record_of_a_commit_only_the_store_has_is_worked_out_at_once() {
    let (sb, remote, base) = world();
    let ha = Host::new(&sb, &remote, "ha");
    let (da, ida) = ha.attach("attempt-a", &base, "t/alice");
    let (db_, idb) = ha.attach("attempt-b", &base, "t/bob");
    let alice = ha.agent("s-alice", &da, &ida, "t/alice");
    let bob = ha.agent("s-bob", &db_, &idb, "t/bob");
    alice.start();
    alice.edit("docs/notes.txt", "the rate is 100", "the rate is 101");
    bob.start();
    bob.edit("docs/notes.txt", "the rate is 100", "the rate is 102");
    bob.read("README.md");

    let elsewhere = sb.base.join("landing-checkout");
    git(&sb.base, &["clone", "-q", remote.s(), elsewhere.s()]);
    sb.write_file(&elsewhere, "docs/notes.txt", "rates\nthe rate is 101\nrefunds are negative\n");
    git(&elsewhere, &["commit", "-qam", "alice's work"]);
    git(&elsewhere, &["push", "-q", "origin", "main"]);
    let landed = git(&elsewhere, &["rev-parse", "HEAD"]);
    exchange_via_host(&ha, &remote, "a-1");
    assert!(git_ok(&ha.repo, &["cat-file", "-e", &landed]).is_err(), "the repository lacks the commit");

    let r = ha.json(&["land", "--record", &landed, "--task", "t/alice", "--target", "main"]);
    assert_eq!(r["pending"], false, "the store has it: {r:#}");
    assert!(r["notified"].as_i64().unwrap_or(0) >= 1, "Bob is told: {r:#}");
    let rec = ha.sql("SELECT target_tip FROM commit_rec WHERE result = 'landed'");
    assert_eq!(rec[0]["target_tip"], base.as_str());
    let w = ha.json(&["findings", "--task", "t/bob"])["warnings"].as_array().cloned().unwrap_or_default();
    assert!(w.iter().any(|w| w["path"] == "docs/notes.txt" && w["tier"] == "landed_over"), "{w:#?}");
    assert!(git_ok(&ha.repo, &["cat-file", "-e", &landed]).is_err(), "nothing is written into the repository");
}

fn git_ok(cwd: &Path, args: &[&str]) -> Result<String, String> {
    let o = std::process::Command::new("git").args(args).current_dir(cwd).output().unwrap();
    if o.status.success() {
        Ok(String::from_utf8_lossy(&o.stdout).trim().to_string())
    } else {
        Err(String::from_utf8_lossy(&o.stderr).into_owned())
    }
}

// ---------------------------------------------------------------- M4

/// Bytes no compressor shrinks (a 64-bit LCG), for a file that weighs in a bundle.
fn noise(n: usize) -> Vec<u8> {
    let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
    (0..n)
        .map(|_| {
            x = x.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            (x >> 56) as u8
        })
        .collect()
}

/// `--refs-in` may be a git directory (bare or a checkout's) whose `refs/mascc/*` mirror the remote's: mascc fetches
/// from it locally, and its `refs/heads/*` (the remote's branches) are what `push.bundle` never carries; so is a
/// `--have <commit>`. A work in progress on a new base then never carries the base's history: its bundle is a few
/// kilobytes where the base weighs hundreds.
#[test]
fn refs_in_may_be_a_git_directory_and_push_bundle_never_carries_the_remote_s_history() {
    let (sb, remote, _) = world();
    // The remote's main gains a heavy commit (400 KB nothing compresses): the new base.
    let co = sb.base.join("heavy");
    git(&sb.base, &["clone", "-q", remote.s(), co.s()]);
    fs::create_dir_all(co.join("assets")).unwrap();
    fs::write(co.join("assets/blob.bin"), noise(400 * 1024)).unwrap();
    git(&co, &["add", "-A"]);
    git(&co, &["commit", "-qm", "heavy"]);
    git(&co, &["push", "-q", "origin", "main"]);
    let base = git(&remote, &["rev-parse", "main"]);

    let (ha, hb, hc) = (Host::new(&sb, &remote, "ha"), Host::new(&sb, &remote, "hb"), Host::new(&sb, &remote, "hc"));
    let (da, ida) = ha.attach("attempt-a", &base, "t/alice");
    let alice = ha.agent("s-alice", &da, &ida, "t/alice");
    alice.start();
    alice.edit("docs/notes.txt", "the rate is 100", "the rate is 101");
    let size = |d: &Path| fs::metadata(d.join("push.bundle")).unwrap().len();

    // Without knowing the remote's branches, the export carries the base's history.
    let out1 = sb.base.join("out-1");
    ha.sync(&["--refs-out", out1.s()]);
    assert!(size(&out1) > 300 * 1024, "no haves: the base's history is in the bundle ({} bytes)", size(&out1));

    // The host hands its own bare repository as --refs-in: its refs/mascc/* are the remote's (none yet), its branches
    // the remote's. The bundle has the work's objects only, and the remote takes it (its prerequisites are there).
    let out2 = sb.base.join("out-2");
    let r = ha.sync(&["--refs-in", ha.repo.s(), "--refs-out", out2.s()]);
    assert_eq!(r["push"], "written", "{r:#}");
    assert!(size(&out2) < 32 * 1024, "the base's history stays out: {} bytes", size(&out2));
    let verify = git(&remote, &["bundle", "verify", out2.join("push.bundle").s()]);
    assert!(verify.contains(&base), "the base is a prerequisite: {verify}");
    push_export(&remote, &out2);
    assert_eq!(ha.mascc(&["sync", "--once", "--ack", out2.s()]).code, 0);
    assert!(has_ref(&remote, "refs/mascc/hosts/ha/log") && has_ref(&remote, &format!("refs/mascc/wip/{ida}")), "{:?}", mascc_refs(&remote));

    // hb's host mirrors the remote into a checkout of its own (not bare): --refs-in reads it, and hb applies ha's log.
    let mirror = sb.base.join("hb-mirror");
    git(&sb.base, &["clone", "-q", remote.s(), mirror.s()]);
    git(&mirror, &["fetch", "-q", "origin", "+refs/mascc/*:refs/mascc/*"]);
    let r = hb.sync(&["--refs-in", mirror.s(), "--refs-out", sb.base.join("out-b").s()]);
    assert_eq!(r["applied"][0]["host"], "ha", "{r:#}");
    let wip = git(&remote, &["rev-parse", &format!("refs/mascc/wip/{ida}")]);
    assert!(git_ok(&hb.state_dir().join("objects.git"), &["cat-file", "-e", &format!("{wip}^{{commit}}")]).is_ok(), "ha's work in progress is in hb's store");

    // --have: the host names a commit the remote has (here the base), with no --refs-in at all.
    let (dc, idc) = hc.attach("attempt-c", &base, "t/carol");
    let carol = hc.agent("s-carol", &dc, &idc, "t/carol");
    carol.start();
    carol.edit("README.md", "# demo", "# demo, by carol");
    let out3 = sb.base.join("out-3");
    let r = hc.mascc(&["sync", "--once", "--have", &base, "--json"]);
    assert_eq!(r.code, 1, "--have goes with --refs-out: {}{}", r.stdout, r.stderr);
    hc.sync(&["--refs-out", out3.s(), "--have", &base]);
    assert!(size(&out3) < 32 * 1024, "--have keeps the base's history out: {} bytes", size(&out3));
}

// ---------------------------------------------------------------- M5

/// Under `MASCC_STORE`, the store is made at its first use, by an attach (whatever the cwd), a hook or a sync, as
/// `mascc setup` makes it: missing parents too, its host from `MASCC_MACHINE`, its remote identity. Nothing is written
/// into the repository or the state home. Two processes making it at once make one store. A repository with no remote
/// and no `MASCC_REMOTE_ID` makes none. A store made without `MASCC_MACHINE` is host `local`'s, and a sync with
/// `MASCC_MACHINE` set says what happened.
#[test]
fn mascc_store_is_made_at_first_use_and_nothing_is_written_into_the_repository_or_home() {
    let (sb, remote, base) = world();
    let home = sb.base.join("fresh-home");
    fs::create_dir_all(&home).unwrap();
    let mascc_home = home.join(".mascc");
    let repo = sb.base.join("host/base-1.git");
    git(&sb.base, &["clone", "-q", "--bare", remote.s(), repo.s()]);
    let before = listing(&repo);
    let checkout = |name: &str| {
        let d = sb.base.join("host").join(name);
        fs::create_dir_all(&d).unwrap();
        for (f, text) in FILES {
            sb.write_file(&d, f, text);
        }
        d
    };
    let env_for = |store: &Path, machine: Option<&'static str>| -> Vec<(String, String)> {
        let mut v = vec![("HOME".to_string(), home.s().to_string()), (env::HOME.to_string(), mascc_home.s().to_string()), (env::STORE.to_string(), store.s().to_string())];
        if let Some(m) = machine {
            v.push((env::MACHINE.to_string(), m.to_string()));
        }
        v
    };
    let run = |args: &[&str], cwd: &Path, env: &[(String, String)]| -> Run {
        let e: Vec<(&str, &str)> = env.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        sb.mascc_with(args, cwd, None, &e)
    };
    let attach = |dir: &Path, task: &str, cwd: &Path, env: &[(String, String)]| run(&["workspace", "attach", dir.s(), "--repo", repo.s(), "--base", &base, "--task", task, "--agent", "a"], cwd, env);

    // The first call is an attach, with the bare repository as its cwd: the store and its missing parents are made.
    let store1 = sb.base.join("stores/missing/parents/one");
    let env1 = env_for(&store1, Some("hx"));
    let r = attach(&checkout("one"), "t/one", &repo, &env1);
    assert_eq!(r.code, 0, "{}{}", r.stdout, r.stderr);
    assert!(store1.join("state.db").is_file() && store1.join("objects.git/HEAD").is_file(), "the store is made");
    let id: Value = serde_json::from_str(&fs::read_to_string(store1.join("store.json")).unwrap()).unwrap();
    assert_eq!(id["host"], "hx", "{id}");
    assert_eq!(id["remoteId"], remote.canonicalize().unwrap().s().trim_end_matches(".git"), "{id}");
    assert_eq!(sql_at(&store1.join("state.db"), "SELECT value FROM meta WHERE key = 'host'")[0]["value"], "hx");
    let r = run(&["sync", "--once", "--json"], &repo, &env1);
    assert_eq!(r.code, 0, "{}{}", r.stdout, r.stderr);
    assert!(has_ref(&remote, "refs/mascc/hosts/hx/log"), "{:?}", mascc_refs(&remote));

    // With cwd = /, the same.
    let store2 = sb.base.join("stores/two");
    let env2 = env_for(&store2, Some("hy"));
    let r = attach(&checkout("two"), "t/two", Path::new("/"), &env2);
    assert_eq!(r.code, 0, "{}{}", r.stdout, r.stderr);
    assert!(store2.join("state.db").is_file());

    // A sync as the first call makes it too; so does a hook.
    let store3 = sb.base.join("stores/three");
    let r = run(&["sync", "--once", "--refs-out", sb.base.join("out-3").s()], &repo, &env_for(&store3, Some("hz")));
    assert_eq!(r.code, 0, "{}{}", r.stdout, r.stderr);
    assert!(store3.join("state.db").is_file());
    let store4 = sb.base.join("stores/four");
    let d4 = checkout("four");
    let mut agent = ClaudeAgent::new(&sb, "s-four", &d4).env("MASCC_REPO", repo.s());
    for (k, v) in env_for(&store4, Some("hw")) {
        agent = agent.env(&k, &v);
    }
    agent.start();
    assert!(store4.join("state.db").is_file(), "a hook made the store");
    assert_eq!(sql_at(&store4.join("state.db"), "SELECT value FROM meta WHERE key = 'host'")[0]["value"], "hw");

    // Two processes making one store at once: one store, both works in it.
    let store5 = sb.base.join("stores/five");
    let env5 = env_for(&store5, Some("hv"));
    let (d5a, d5b) = (checkout("five-a"), checkout("five-b"));
    let e5: Vec<(&str, &str)> = env5.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    let penv = sb.process_env(&e5);
    let spawn = |d: &Path, task: &str| {
        std::process::Command::new(&sb.bin[0])
            .args(&sb.bin[1..])
            .args(["workspace", "attach", d.s(), "--repo", repo.s(), "--base", &base, "--task", task])
            .current_dir(&repo)
            .env_clear()
            .envs(&penv)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap()
    };
    let (ca, cb) = (spawn(&d5a, "t/five-a"), spawn(&d5b, "t/five-b"));
    let (ra, rb) = (ca.wait_with_output().unwrap(), cb.wait_with_output().unwrap());
    assert!(ra.status.success() && rb.status.success(), "{} / {}", String::from_utf8_lossy(&ra.stderr), String::from_utf8_lossy(&rb.stderr));
    let ws = sql_at(&store5.join("state.db"), "SELECT COUNT(*) AS n FROM workspace WHERE kind = 'attached'");
    assert_eq!(ws[0]["n"], 2, "one store with both attachments");

    // Nothing was written into the repository or the home.
    assert!(listing(&repo) == before, "the repository is untouched");
    assert!(listing(&home).is_empty(), "nothing in HOME: {:?}", listing(&home).iter().map(|(p, _)| p.clone()).collect::<Vec<_>>());

    // A repository with no remote and no MASCC_REMOTE_ID makes no store; with MASCC_REMOTE_ID it does.
    let bare = sb.base.join("host/no-remote.git");
    git(&sb.base, &["init", "-q", "--bare", bare.s()]);
    git(&bare, &["fetch", "-q", remote.s(), "main:main"]);
    let store6 = sb.base.join("stores/six");
    let r = run(&["workspace", "attach", checkout("six").s(), "--repo", bare.s(), "--base", &base, "--task", "t/six"], &bare, &env_for(&store6, Some("hu")));
    assert_ne!(r.code, 0, "{}{}", r.stdout, r.stderr);
    assert!(r.stderr.contains("MASCC_REMOTE_ID") && !store6.exists(), "{}", r.stderr);
    let mut env6 = env_for(&store6, Some("hu"));
    env6.push(("MASCC_REMOTE_ID".into(), "example.com/o/r".into()));
    let r = run(&["workspace", "attach", checkout("six").s(), "--repo", bare.s(), "--base", &base, "--task", "t/six"], &bare, &env6);
    assert_eq!(r.code, 0, "{}{}", r.stdout, r.stderr);

    // Made without MASCC_MACHINE: host `local`; a sync with MASCC_MACHINE set says how the store was made.
    let store7 = sb.base.join("stores/seven");
    let r = attach(&checkout("seven"), "t/seven", &repo, &env_for(&store7, None));
    assert_eq!(r.code, 0, "{}{}", r.stdout, r.stderr);
    let r = run(&["sync", "--once"], &repo, &env_for(&store7, Some("ht")));
    assert_eq!(r.code, 1, "{}{}", r.stdout, r.stderr);
    assert!(r.stderr.contains("made as host local") && r.stderr.contains("mascc workspace attach") && r.stderr.contains("MASCC_MACHINE on every call"), "{}", r.stderr);
}

// ---------------------------------------------------------------- M6

/// With no sync transport configured (`sync.transport: off`, the default: an external program runs `mascc sync`), a
/// hook never pushes, fetches or waits for the sync: a whole session, its turn's end and its end included, leaves the
/// remote and the store's object database as they were, and returns at once while a sync holds the store's lock.
#[test]
fn hooks_never_push_fetch_or_wait_when_no_sync_transport_is_configured() {
    let (sb, remote, base) = world();
    let ha = Host::new(&sb, &remote, "ha");
    let (da, ida) = ha.attach("attempt-a", &base, "t/alice");
    let alice = ha.agent("s-alice", &da, &ida, "t/alice");
    // An external sync holds the store's lock all along.
    let state = ha.state_dir();
    let lock = fs::OpenOptions::new().create(true).truncate(false).write(true).open(state.join("sync.lock")).unwrap();
    lock.try_lock().unwrap();
    let t = Instant::now();
    alice.start();
    alice.read("docs/notes.txt");
    alice.edit("docs/notes.txt", "the rate is 100", "the rate is 101");
    let stop = Instant::now();
    alice.stop();
    let stop = stop.elapsed();
    alice.end();
    let all = t.elapsed();
    assert!(stop < Duration::from_millis(1900), "the turn's end waited for the sync's lock: {stop:?}");
    assert!(mascc_refs(&remote).is_empty(), "nothing pushed: {:?}", mascc_refs(&remote));
    let odb = state.join("objects.git");
    assert!(!odb.exists() || mascc_refs(&odb).is_empty(), "nothing fetched or published: {:?}", mascc_refs(&odb));
    drop(lock);
    // The same turn's end with a transport configured does wait for the lock (and then leaves the push to the sync).
    fs::write(state.join("policy.json"), serde_json::json!({"version": 1, "sync": {"transport": "git"}}).to_string()).unwrap();
    let lock = fs::OpenOptions::new().create(true).truncate(false).write(true).open(state.join("sync.lock")).unwrap();
    // alice's background work may hold the lock for a moment after the first one was dropped.
    let until = Instant::now() + Duration::from_secs(30);
    while let Err(e) = lock.try_lock() {
        assert!(Instant::now() < until, "the sync lock stayed held: {e:?}");
        std::thread::sleep(Duration::from_millis(50));
    }
    let bob = ha.agent("s-bob", &da, &ida, "t/alice");
    bob.start();
    let t2 = Instant::now();
    bob.stop();
    assert!(t2.elapsed() >= Duration::from_millis(1900), "with a transport the turn's end waits for the lock: {:?}", t2.elapsed());
    drop(lock);
    fs::remove_file(state.join("policy.json")).unwrap();
    // The external program's sync carries the session's events.
    let r = ha.sync(&["--refs-out", sb.base.join("out").s()]);
    assert_eq!(r["push"], "written", "{r:#}");
    assert!(r["batch"]["entries"].as_i64().unwrap_or(0) > 0, "{r:#}");
    let _ = all;
}

// ---------------------------------------------------------------- M7

/// A host lost its store and made a new one under the same host id: its sync is refused (the remote's log is another
/// store's) and says `sync adopt`. `sync adopt --force` continues that log: this store's entries follow the remote's
/// last, its works are numbered after the old store's, and the old store's open works are ended for every host. The
/// next sync is a fast-forward of the log.
#[test]
fn sync_adopt_lets_a_new_store_continue_its_host_s_log() {
    let (sb, remote, base) = world();
    let (ha, hb) = (Host::new(&sb, &remote, "ha"), Host::new(&sb, &remote, "hb"));
    let (da, ida) = ha.attach("attempt-a", &base, "t/alice");
    let alice = ha.agent("s-alice", &da, &ida, "t/alice");
    alice.start();
    alice.edit("docs/notes.txt", "the rate is 100", "the rate is 101");
    ha.sync(&[]);
    hb.sync(&[]);
    let old_tip = git(&remote, &["rev-parse", "refs/mascc/hosts/ha/log"]);
    let old_last: i64 = ha.sql("SELECT MAX(seq) AS n FROM event_log WHERE host = 'ha'")[0]["n"].as_i64().unwrap();
    assert_eq!(hb.sql("SELECT status FROM txn WHERE host = 'ha' AND host_id = 1")[0]["status"], "open", "hb knows ha's work ha:1");
    assert!(has_ref(&remote, &format!("refs/mascc/wip/{ida}")));

    // ha's store is gone; a new one, same host id, a new attempt.
    let ha2 = Host::at(&sb, &remote, "ha", "host-ha-again");
    let (d2, id2) = ha2.attach("attempt-a2", &base, "t/alice-2");
    let alice2 = ha2.agent("s-alice-2", &d2, &id2, "t/alice-2");
    alice2.start();
    alice2.edit("README.md", "# demo", "# demo again");
    let r = ha2.mascc(&["sync", "--once"]);
    assert_eq!(r.code, 1, "{}{}", r.stdout, r.stderr);
    assert!(r.stderr.contains("another store") && r.stderr.contains("sync adopt --force"), "{}", r.stderr);
    let r = ha2.mascc(&["sync", "adopt"]);
    assert_eq!(r.code, 1, "adopt needs --force: {}{}", r.stdout, r.stderr);
    assert!(r.stderr.contains("--force") && r.stderr.contains("lost"), "{}", r.stderr);

    let a = ha2.json(&["sync", "adopt", "--force"]);
    assert_eq!(a["continuesAfter"].as_i64(), Some(old_last), "{a:#}");
    assert_eq!(a["worksAfter"], 1, "{a:#}");
    assert_eq!(a["ended"], serde_json::json!(["ha:1"]), "the old store's open work: {a:#}");
    let own = ha2.sql("SELECT MIN(seq) AS lo FROM event_log WHERE host = 'ha'");
    assert_eq!(own[0]["lo"].as_i64(), Some(old_last + 1), "its entries follow the remote's");
    let work = ha2.sql("SELECT host_id FROM txn WHERE task_key = 't/alice-2'");
    assert_eq!(work[0]["host_id"], 2, "its work is ha:2, never ha:1 again");
    let again = ha2.json(&["sync", "adopt", "--force"]);
    assert_eq!(again["already"], true, "{again:#}");

    // The next sync fast-forwards the log; hb learns that ha:1 ended and that ha:2 is a new work.
    let r = ha2.sync(&[]);
    assert_eq!(r["push"], "pushed", "{r:#}");
    assert_eq!(r["batch"]["from"].as_i64(), Some(old_last + 1), "{r:#}");
    let new_tip = git(&remote, &["rev-parse", "refs/mascc/hosts/ha/log"]);
    assert!(git_ok(&remote, &["merge-base", "--is-ancestor", &old_tip, &new_tip]).is_ok(), "a fast-forward");
    assert!(!has_ref(&remote, &format!("refs/mascc/wip/{ida}")), "the old work's work in progress is gone: {:?}", mascc_refs(&remote));
    let r = hb.sync(&[]);
    assert!(r["errors"].as_array().unwrap().is_empty(), "{r:#}");
    assert_eq!(hb.sql("SELECT status FROM txn WHERE host = 'ha' AND host_id = 1")[0]["status"], "aborted");
    let new = hb.sql("SELECT status, task_key FROM txn WHERE host = 'ha' AND host_id = 2");
    assert_eq!(new[0]["task_key"], "t/alice-2", "{new:?}");
    assert_eq!(new[0]["status"], "open");
}

// ---------------------------------------------------------------- M8

/// `mascc sync remote-id <url>` prints the remote identity mascc derives from a URL: the same for every form of one
/// remote. It needs no repository.
#[test]
fn sync_remote_id_prints_the_normalised_remote_identity() {
    let sb = Sandbox::with(RepoOptions::new().no_setup());
    let outside = sb.base.join("outside");
    fs::create_dir_all(&outside).unwrap();
    for u in ["git@github.com:o/r.git", "ssh://git@github.com:22/o/r", "https://user@GitHub.com/o/r.git/"] {
        let r = sb.mascc(&["sync", "remote-id", u], &outside);
        assert_eq!((r.code, r.stdout.as_str()), (0, "github.com/o/r\n"), "{u}: {}", r.stderr);
    }
    let r = sb.mascc(&["sync", "remote-id", "https://host:8443/x.git", "--json"], &outside);
    let v: Value = serde_json::from_str(&r.stdout).unwrap();
    assert_eq!(v["remoteId"], "host:8443/x", "{v}");
    assert_eq!(sb.mascc(&["sync", "remote-id"], &outside).code, 1);
}

// ---------------------------------------------------------------- M9

/// `findings --all --hosts` also lists the warnings other hosts' hooks delivered to their sessions, from their logs:
/// the host, the session, and the warning with the id it has on every host. Without `--hosts`, nothing of the kind.
#[test]
fn findings_all_hosts_lists_the_warnings_delivered_on_other_hosts() {
    let (sb, remote, base) = world();
    let (ha, hb) = (Host::new(&sb, &remote, "ha"), Host::new(&sb, &remote, "hb"));
    let (da, ida) = ha.attach("attempt-a", &base, "t/alice");
    let (db_, idb) = hb.attach("attempt-b", &base, "t/bob");
    let alice = ha.agent("s-alice", &da, &ida, "t/alice");
    let bob = hb.agent("s-bob", &db_, &idb, "t/bob");
    alice.start();
    alice.edit("docs/notes.txt", "the rate is 100", "the rate is 101");
    ha.sync(&[]);
    bob.start();
    hb.sync(&[]);
    let told = bob.edit("docs/notes.txt", "the rate is 100", "the rate is 102");
    let ids = warning_ids(&told);
    assert!(!ids.is_empty(), "Bob is warned on hb: {}", told.context);
    hb.sync(&[]);
    ha.sync(&[]);

    let plain = ha.json(&["findings", "--all"]);
    assert!(plain.get("deliveredElsewhere").is_none(), "{plain:#}");
    let v = ha.json(&["findings", "--all", "--hosts"]);
    let d = v["deliveredElsewhere"].as_array().unwrap();
    let bobs: Vec<&Value> = d.iter().filter(|x| x["host"] == "hb" && x["session"] == "s-bob").collect();
    assert!(!bobs.is_empty(), "{v:#}");
    assert!(bobs.iter().all(|x| x["task"] == "t/bob" && x["path"] == "docs/notes.txt"), "{v:#}");
    assert!(bobs.iter().any(|x| x["warning"]["id"].as_str().is_some_and(|i| ids.iter().any(|w| w == i))), "the id Bob was shown: {ids:?}; {v:#}");
    // After the cursor: nothing new.
    let later = ha.json(&["findings", "--all", "--hosts", "--since", v["cursor"].as_str().unwrap()]);
    assert_eq!(later["deliveredElsewhere"], serde_json::json!([]), "{later:#}");
    let text = ha.mascc(&["findings", "--all", "--hosts"]);
    assert!(text.stdout.contains("Delivered on other hosts:") && text.stdout.contains("hb at"), "{}", text.stdout);
    let r = ha.mascc(&["findings", "--task", "t/alice", "--hosts"]);
    assert_eq!(r.code, 1, "--hosts goes with --all: {}{}", r.stdout, r.stderr);
}
