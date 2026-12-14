//! Conformance: one task key is one work across hosts (spec/distributed.md §2 "A work's current host", review R9). Two
//! hosts here are two state directories (`MASCC_HOME`) with their own `MASCC_MACHINE`, each with a bare repository
//! cloned from one bare remote, syncing with `mascc sync --once`. A task's attempt begun on one host moves to the other:
//! the other host's attach of the task continues the same work (its global id, its workspace id), the first host stops
//! treating it as its own, the attempt is never warned about its own earlier lines, and the warnings a third work
//! queued for it keep their ids.

use std::fs;
use std::path::{Path, PathBuf};

use mascc_conformance::*;
use serde_json::Value;

const NOTES: &str = "rates\nthe rate is 100\nrefunds are negative\n";
const README: &str = "# demo\nsee the notes\n";
const FILES: &[(&str, &str)] = &[("docs/notes.txt", NOTES), ("README.md", README), ("src/app.py", "def foo(a):\n    return a * 2\n")];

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

    /// `mascc sync --once --json`, which must succeed; its report.
    fn sync(&self) -> Value {
        let r = self.mascc(&["sync", "--once", "--json"]);
        assert_eq!(r.code, 0, "sync on {}: {}{}", self.name, r.stdout, r.stderr);
        serde_json::from_str(&r.stdout).unwrap_or_else(|e| panic!("sync --json ({e}): {}", r.stdout))
    }

    /// A directory of this host with the repository's files at the base, and `files` over them (an attempt's edits so
    /// far, as its host copies them along).
    fn dir(&self, name: &str, files: &[(&str, &str)]) -> PathBuf {
        let d = self.sb.base.join(format!("host-{}", self.name)).join(name);
        fs::create_dir_all(&d).unwrap();
        for (f, text) in FILES.iter().chain(files) {
            self.sb.write_file(&d, f, text);
        }
        d
    }

    /// Attach `dir` for `task`: the attach's JSON.
    fn attach(&self, dir: &Path, base: &str, task: &str) -> Value {
        let r = self.mascc(&["workspace", "attach", dir.s(), "--repo", self.repo.s(), "--base", base, "--task", task, "--agent", task, "--json"]);
        assert_eq!(r.code, 0, "attach on {}: {}{}", self.name, r.stdout, r.stderr);
        serde_json::from_str(&r.stdout).unwrap()
    }

    fn agent(&self, session: &str, dir: &Path, id: &str, task: &str) -> ClaudeAgent<'a> {
        ClaudeAgent::new(self.sb, session, dir)
            .env(env::HOME, self.home.s())
            .env(env::MACHINE, self.name)
            .env("MASCC_REPO", self.repo.s())
            .env("MASCC_WORKSPACE", id)
            .env(env::AGENT, task)
            .env(env::TASK, task)
            .env("MASCC_ANSWER", "full")
    }

    fn state_dir(&self) -> PathBuf {
        let r = self.mascc(&["store", "path"]);
        assert_eq!(r.code, 0, "{}", r.stderr);
        PathBuf::from(r.stdout.trim()).parent().unwrap().to_path_buf()
    }

    fn sql(&self, query: &str) -> Vec<Value> {
        let r = self.mascc(&["store", "path"]);
        assert_eq!(r.code, 0, "{}", r.stderr);
        let db = rusqlite::Connection::open_with_flags(r.stdout.trim(), rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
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

    /// The works of `task` in this host's store: global id, current host, workspace, status.
    fn works(&self, task: &str) -> Vec<Value> {
        self.sql(&format!(
            "SELECT host || ':' || host_id AS gid, COALESCE(current_host, host) AS current, workspace_id AS ws, status FROM txn WHERE task_key = '{task}' ORDER BY id"
        ))
    }

    /// This host's own log entries about the work `gid` after its entry `since`.
    fn logged_about(&self, gid: &str, since: i64) -> Vec<Value> {
        self.sql(&format!("SELECT seq, kind, body_json FROM event_log WHERE host = '{}' AND work = '{gid}' AND seq > {since} ORDER BY seq", self.name))
    }

    fn last_seq(&self) -> i64 {
        self.sql(&format!("SELECT COALESCE(MAX(seq), 0) AS n FROM event_log WHERE host = '{}'", self.name))[0]["n"].as_i64().unwrap()
    }

    /// The warnings queued in this host's feed, by work: `(task, warning id)`.
    fn feed(&self) -> Vec<(String, String)> {
        let r = self.mascc(&["findings", "--all", "--json"]);
        assert_eq!(r.code, 0, "{}", r.stderr);
        let v: Value = serde_json::from_str(&r.stdout).unwrap();
        let mut out: Vec<(String, String)> = v["works"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|w| {
                let task = w["task"].as_str().unwrap_or_default().to_string();
                w["warnings"].as_array().unwrap().iter().filter_map(move |x| x["id"].as_str().map(|id| (task.clone(), id.to_string())))
            })
            .collect();
        out.sort();
        out
    }
}

/// The remote's ref of `name`, with the host its last commit names (`Mascc-Host`).
fn ref_host(remote: &Path, name: &str) -> Option<String> {
    let oid = git(remote, &["for-each-ref", "--format=%(objectname)", name]);
    if oid.trim().is_empty() {
        return None;
    }
    let msg = git(remote, &["log", "-1", "--format=%B", oid.trim()]);
    msg.lines().find_map(|l| l.strip_prefix("Mascc-Host: ")).map(str::to_string)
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

/// An attempt of the task `t/attempt` begins on ha and moves to hb mid-session (hb's attach of the task, in a directory
/// with the attempt's files so far). hb continues the same work: ha's global id and workspace id, current host hb. The
/// warning a third work (`t/carol`, on ha) queued for the attempt before it moved is told on hb with the same id; the
/// attempt is never warned about its own earlier lines on ha; ha stops treating the work as its own (its session
/// superseded, its attachment closed, nothing more of it in its log, the work-in-progress ref hb's now); and a new
/// clash between the third work and the moved attempt has one id on both hosts.
#[test]
fn an_attempt_moves_from_one_host_to_another_mid_session_and_continues_the_same_work() {
    let (sb, remote, base) = world();
    let (ha, hb) = (Host::new(&sb, &remote, "ha"), Host::new(&sb, &remote, "hb"));
    let task = "t/attempt";

    // The attempt on ha changes two places: the notes' rate, and the README's second line.
    let da = ha.dir("attempt-a", &[]);
    let ida = ha.attach(&da, &base, task)["id"].as_str().unwrap().to_string();
    let on_a = ha.agent("s-attempt-a", &da, &ida, task);
    on_a.start();
    on_a.read("docs/notes.txt");
    on_a.edit("docs/notes.txt", "the rate is 100", "the rate is 101");
    on_a.edit("README.md", "see the notes", "see the notes on rates");
    // A third work on ha, Carol's, changes the README's line too: the attempt has a warning queued about it.
    let dc = ha.dir("carol", &[]);
    let idc = ha.attach(&dc, &base, "t/carol")["id"].as_str().unwrap().to_string();
    let carol = ha.agent("s-carol", &dc, &idc, "t/carol");
    carol.start();
    let told_c = carol.edit("README.md", "see the notes", "see the notes first");
    assert!(told_c.context.contains("README.md"), "Carol is warned of the attempt's line: {}", told_c.context);
    let queued: Vec<String> = ha.feed().into_iter().filter(|(t, _)| t == task).map(|(_, id)| id).collect();
    assert_eq!(queued.len(), 1, "the attempt has one warning queued about Carol's change: {:?}", ha.feed());
    let works_a = ha.works(task);
    assert_eq!(works_a.len(), 1, "{works_a:?}");
    let gid = works_a[0]["gid"].as_str().unwrap().to_string();
    assert!(gid.starts_with("ha:"), "{gid}");

    ha.sync();
    hb.sync();
    assert_eq!(hb.works(task).len(), 1, "hb knows the attempt's work from ha's log: {:?}", hb.works(task));

    // The attempt moves to hb mid-session: its host copies the files along and attaches the task there.
    let db_ = hb.dir("attempt-b", &[("docs/notes.txt", &NOTES.replace("100", "101")), ("README.md", &README.replace("see the notes", "see the notes on rates"))]);
    let att = hb.attach(&db_, &base, task);
    let idb = att["id"].as_str().unwrap().to_string();
    assert_eq!(idb, ida, "the same workspace: hb continues the task's work: {att:#}");
    let works_b = hb.works(task);
    assert_eq!(works_b.len(), 1, "one work of the task on hb: {works_b:?}");
    assert_eq!((works_b[0]["gid"].as_str(), works_b[0]["current"].as_str(), works_b[0]["status"].as_str()), (Some(gid.as_str()), Some("hb"), Some("open")), "ha's global id, hb its current host");
    // The window: ha has not learnt of the handoff yet, and its session writes once more. On ha that is still the
    // work's (recorded and logged as ever); elsewhere it comes after the handoff and changes nothing.
    on_a.edit("src/app.py", "return a * 2", "return a * 3");
    let window = ha.sql("SELECT COUNT(*) AS n FROM call c JOIN txn t ON t.id = c.txn_id WHERE c.session_id = 's-attempt-a' AND c.tool_name = 'Edit' AND t.task_key = 't/attempt'");
    assert_eq!(window[0]["n"], 3, "ha records its window write as the work's: {window:?}");

    // On hb the attempt's next step is told the third work's warning, with the id it had on ha; changing its own earlier
    // line again warns it of nothing.
    let on_b = hb.agent("s-attempt-b", &db_, &idb, task);
    on_b.start();
    let first = on_b.read("docs/notes.txt");
    assert_eq!(warning_ids(&first), queued, "the third work's warning, under its id: {}", first.context);
    let again = on_b.edit("docs/notes.txt", "the rate is 101", "the rate is 103");
    assert!(warning_ids(&again).is_empty() && !again.context.contains("docs/notes.txt"), "never warned about its own earlier lines: {}", again.context);
    let readme = on_b.edit("README.md", "see the notes on rates", "see the notes on rates and refunds");
    assert!(!readme.context.contains("s-attempt-a") && !readme.context.contains("its own"), "{}", readme.context);
    assert!(hb.feed().iter().all(|(t, _)| t != task), "nothing queued for the attempt on hb: {:?}", hb.feed());

    // hb's log carries the handoff; ha applies it and stops treating the work as its own.
    let r = hb.sync();
    assert_eq!(r["push"], "pushed", "{r:#}");
    assert_eq!(ref_host(&remote, &format!("refs/mascc/wip/{ida}")).as_deref(), Some("hb"), "the work in progress is hb's now");
    ha.sync();
    let ha_seq_before = ha.last_seq();
    // hb applies ha's window write and drops it: the attempt on hb is not warned when it changes that line too.
    hb.sync();
    let dropped = hb.sql("SELECT COUNT(*) AS n FROM call WHERE session_id = 's-attempt-a' AND input_json LIKE '%app.py%'");
    assert_eq!(dropped[0]["n"], 0, "ha's window write is not recorded on hb: {dropped:?}");
    let same_line = on_b.edit("src/app.py", "return a * 2", "return a * 4");
    assert!(warning_ids(&same_line).is_empty() && !same_line.context.contains("app.py"), "{}", same_line.context);
    // ha's session is told, once, at its next step, and that step is not recorded.
    let told_a = on_a.read("README.md");
    assert!(told_a.context.contains("continues on host hb"), "ha's agent is told its work moved: {}", told_a.context);
    assert!(!on_a.read("README.md").context.contains("continues on host hb"), "once");
    assert_eq!(ha.sql("SELECT COUNT(*) AS n FROM call WHERE session_id = 's-attempt-a' AND tool_name = 'Read'")[0]["n"], 1, "nothing recorded after the handoff");
    let works_a = ha.works(task);
    assert_eq!(works_a.len(), 1, "{works_a:?}");
    assert_eq!((works_a[0]["gid"].as_str(), works_a[0]["current"].as_str(), works_a[0]["status"].as_str()), (Some(gid.as_str()), Some("hb"), Some("open")), "on ha too");
    let s = ha.sql("SELECT end_reason FROM session WHERE id = 's-attempt-a'");
    assert_eq!(s[0]["end_reason"], "superseded", "ha's session of the attempt is superseded: {s:?}");
    let ws = ha.sql(&format!("SELECT machine, removed_at FROM workspace WHERE id = '{ida}'"));
    assert_eq!((ws[0]["machine"].as_str(), &ws[0]["removed_at"]), (Some("hb"), &Value::Null), "the workspace is hb's now, and live: {ws:?}");
    assert!(!ha.state_dir().join("attached").join(&ida).exists(), "ha's attachment of the attempt is closed");
    assert!(ha.state_dir().join("attached").join(&idc).exists(), "Carol's is not");
    // ha's sync leaves hb's ref, and logs nothing of the work: its events come from hb's log.
    let r = ha.sync();
    assert_eq!(ref_host(&remote, &format!("refs/mascc/wip/{ida}")).as_deref(), Some("hb"), "{r:#}");
    assert_eq!(ha.logged_about(&gid, ha_seq_before), Vec::<Value>::new(), "ha logged nothing of the work after the handoff");

    // A new clash between Carol and the moved attempt: one id on both hosts.
    let told = carol.edit("docs/notes.txt", "the rate is 100", "the rate is 99");
    assert!(told.context.contains("docs/notes.txt"), "Carol is warned of the attempt's lines on hb: {}", told.context);
    ha.sync();
    hb.sync();
    let (fa, fb) = (ha.feed(), hb.feed());
    assert!(fa.iter().any(|(t, _)| t == task), "the attempt has Carol's change queued: {fa:?}");
    // The same ids on both hosts. One more on ha: the warning its session was shown in the window, which hb showed to
    // the attempt's session there; ha, which does not continue the work, keeps it queued for the work's next session.
    let extra: Vec<&(String, String)> = fa.iter().filter(|x| !fb.contains(x)).collect();
    assert!(fb.iter().all(|x| fa.contains(x)), "hb's warnings are ha's, with their ids: ha {fa:?}, hb {fb:?}");
    assert_eq!(extra.iter().map(|(_, id)| id.clone()).collect::<Vec<_>>(), queued, "ha {fa:?}, hb {fb:?}");
    let told_b = on_b.read("README.md");
    let expect: Vec<String> = fb.iter().filter(|(t, _)| t == task).map(|(_, id)| id.clone()).collect();
    assert_eq!(warning_ids(&told_b), expect, "told on hb under that id: {}", told_b.context);
}

/// `workspace release --task`: an explicit handoff. ha releases its work of the task (open still, continued by no host:
/// its session ended, its attachment closed); a host that does not continue the work can't release it; hb's attach
/// of the task continues it under ha's id, and ha learns it.
#[test]
fn a_released_work_is_continued_by_the_next_attach_on_any_host() {
    let (sb, remote, base) = world();
    let (ha, hb) = (Host::new(&sb, &remote, "ha"), Host::new(&sb, &remote, "hb"));
    let task = "t/handed";
    let da = ha.dir("attempt-a", &[]);
    let ida = ha.attach(&da, &base, task)["id"].as_str().unwrap().to_string();
    let on_a = ha.agent("s-a", &da, &ida, task);
    on_a.start();
    on_a.edit("docs/notes.txt", "the rate is 100", "the rate is 101");
    let gid = ha.works(task)[0]["gid"].as_str().unwrap().to_string();
    ha.sync();
    hb.sync();

    // hb does not continue it: it can't release it.
    let r = hb.mascc(&["workspace", "release", "--task", task, "--repo", hb.repo.s()]);
    assert_eq!(r.code, 2, "{}{}", r.stdout, r.stderr);
    assert!(r.stderr.contains("continued by host ha"), "{}", r.stderr);

    let r = ha.mascc(&["workspace", "release", "--task", task, "--repo", ha.repo.s(), "--json"]);
    assert_eq!(r.code, 0, "{}{}", r.stdout, r.stderr);
    let v: Value = serde_json::from_str(&r.stdout).unwrap();
    assert_eq!((v["work"].as_str(), v["released"].as_bool(), v["detached"].as_bool()), (Some(gid.as_str()), Some(true), Some(true)), "{v:#}");
    let w = ha.works(task);
    assert_eq!((w[0]["current"].as_str(), w[0]["status"].as_str()), (Some(""), Some("open")), "open, continued by no host: {w:?}");
    assert_eq!(ha.sql("SELECT end_reason FROM session WHERE id = 's-a'")[0]["end_reason"], "released");
    assert!(!ha.state_dir().join("attached").join(&ida).exists(), "its attachment closed");
    let r = ha.mascc(&["workspace", "release", "--task", task, "--repo", ha.repo.s()]);
    assert_eq!(r.code, 0, "{}", r.stderr);
    assert!(r.stdout.contains("released already"), "{}", r.stdout);

    ha.sync();
    hb.sync();
    assert_eq!(hb.works(task)[0]["current"].as_str(), Some(""), "hb learns the release: {:?}", hb.works(task));
    let db_ = hb.dir("attempt-b", &[("docs/notes.txt", &NOTES.replace("100", "101"))]);
    let att = hb.attach(&db_, &base, task);
    assert_eq!(att["id"].as_str(), Some(ida.as_str()), "{att:#}");
    let w = hb.works(task);
    assert_eq!((w.len(), w[0]["gid"].as_str(), w[0]["current"].as_str()), (1, Some(gid.as_str()), Some("hb")), "{w:?}");
    let ev = hb.sql("SELECT detail_json FROM txn_event WHERE kind = 'attach' ORDER BY id DESC LIMIT 1");
    let d: Value = serde_json::from_str(ev[0]["detail_json"].as_str().unwrap()).unwrap();
    assert_eq!(d["handoff"], serde_json::json!({ "from": null }), "continued from no host: {d}");
    let on_b = hb.agent("s-b", &db_, &ida, task);
    on_b.start();
    let r = on_b.edit("docs/notes.txt", "the rate is 101", "the rate is 102");
    assert!(warning_ids(&r).is_empty(), "{}", r.context);
    hb.sync();
    ha.sync();
    assert_eq!(ha.works(task)[0]["current"].as_str(), Some("hb"), "{:?}", ha.works(task));
}

/// Two hosts attach one task before either knows of the other's work (no sync between): two works of one task key,
/// which are never warned against each other, while a third work still is.
#[test]
fn works_of_one_task_key_on_two_hosts_are_never_warned_against_each_other() {
    let (sb, remote, base) = world();
    let (ha, hb) = (Host::new(&sb, &remote, "ha"), Host::new(&sb, &remote, "hb"));
    let task = "t/twice";
    let (da, db_) = (ha.dir("attempt-a", &[]), hb.dir("attempt-b", &[]));
    let ida = ha.attach(&da, &base, task)["id"].as_str().unwrap().to_string();
    let idb = hb.attach(&db_, &base, task)["id"].as_str().unwrap().to_string();
    assert_ne!(ida, idb, "neither knew of the other's work");
    let (on_a, on_b) = (ha.agent("s-a", &da, &ida, task), hb.agent("s-b", &db_, &idb, task));
    on_a.start();
    on_a.edit("docs/notes.txt", "the rate is 100", "the rate is 101");
    on_b.start();
    on_b.edit("docs/notes.txt", "the rate is 100", "the rate is 102");
    ha.sync();
    hb.sync();
    ha.sync();
    assert_eq!(ha.works(task).len(), 2, "{:?}", ha.works(task));
    let r = on_b.edit("docs/notes.txt", "the rate is 102", "the rate is 103");
    assert!(warning_ids(&r).is_empty(), "not warned about its own task's other work: {}", r.context);
    let r = on_a.read("docs/notes.txt");
    assert!(warning_ids(&r).is_empty(), "{}", r.context);
    assert!(ha.feed().is_empty() && hb.feed().is_empty(), "ha {:?}, hb {:?}", ha.feed(), hb.feed());
    // A third work is warned of both.
    let dc = ha.dir("carol", &[]);
    let idc = ha.attach(&dc, &base, "t/carol")["id"].as_str().unwrap().to_string();
    let carol = ha.agent("s-carol", &dc, &idc, "t/carol");
    carol.start();
    let told = carol.edit("docs/notes.txt", "the rate is 100", "the rate is 99");
    assert!(told.context.contains("docs/notes.txt"), "{}", told.context);
}
