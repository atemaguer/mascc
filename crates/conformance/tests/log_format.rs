//! Conformance: hosts of one remote running different mascc releases (spec/distributed.md §3 "Versions"). Each host is
//! a state directory (`MASCC_HOME`) with its own `MASCC_MACHINE` and bare repository, as in distributed_sync.rs. A
//! newer release is emulated with `MASCC_TEST_LOG_FORMAT` (tests only): the process writes and reads that log format.
//!
//! A host that fetches a batch of a newer format than it reads stops that host's log at the batch (nothing of it
//! applied, nothing after it skipped to), keeps syncing everything else, and says so in `sync --once` (exit 1) and in
//! `status`; once it reads that format it applies from that batch on. An entry of a kind it doesn't know, in a format it
//! reads, is skipped and counted.

use std::fs;
use std::path::{Path, PathBuf};

use mascc_conformance::*;
use serde_json::{json, Value};

const FILES: &[(&str, &str)] = &[("docs/notes.txt", "rates\nthe rate is 100\n"), ("README.md", "# demo\n")];
const KNOB: &str = env::TEST_LOG_FORMAT;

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
    /// The log format this host's mascc has (None: the build's).
    format: Option<&'static str>,
}

impl<'a> Host<'a> {
    fn new(sb: &'a Sandbox, remote: &Path, name: &'static str) -> Host<'a> {
        let home = sb.base.join(format!("host-{name}")).join(".mascc");
        fs::create_dir_all(&home).unwrap();
        let repo = sb.base.join(format!("host-{name}")).join("repo.git");
        git(&sb.base, &["clone", "-q", "--bare", remote.s(), repo.s()]);
        let h = Host { sb, name, home, repo, format: None };
        let r = h.mascc(&["setup", "--no-hooks"]);
        assert_eq!(r.code, 0, "setup on {name}: {}{}", r.stdout, r.stderr);
        h
    }

    fn mascc(&self, args: &[&str]) -> Run {
        let mut env = vec![(env::HOME, self.home.s()), (env::MACHINE, self.name)];
        if let Some(f) = self.format {
            env.push((KNOB, f));
        }
        self.sb.mascc_with(args, &self.repo, None, &env)
    }

    /// `mascc sync --once --json`: its exit code, its report and its stderr.
    fn sync(&self) -> (i32, Value, String) {
        let r = self.mascc(&["sync", "--once", "--json"]);
        let v = serde_json::from_str(&r.stdout).unwrap_or_else(|e| panic!("sync --json on {} ({e}): {}{}", self.name, r.stdout, r.stderr));
        (r.code, v, r.stderr)
    }

    /// A new task attached here, and its agent's first steps: its work begins, which this host logs.
    fn attach(&self, base: &str, task: &str) {
        let d = self.sb.base.join(format!("host-{}", self.name)).join(task);
        fs::create_dir_all(&d).unwrap();
        for (f, text) in FILES {
            self.sb.write_file(&d, f, text);
        }
        let r = self.mascc(&["workspace", "attach", d.s(), "--repo", self.repo.s(), "--base", base, "--task", task, "--agent", self.name]);
        assert_eq!(r.code, 0, "attach on {}: {}{}", self.name, r.stdout, r.stderr);
        let id = r.stdout.trim().to_string();
        let mut a = ClaudeAgent::new(self.sb, &format!("s-{task}"), &d)
            .env(env::HOME, self.home.s())
            .env(env::MACHINE, self.name)
            .env("MASCC_REPO", self.repo.s())
            .env("MASCC_WORKSPACE", &id)
            .env(env::AGENT, self.name)
            .env(env::TASK, task);
        if let Some(f) = self.format {
            a = a.env(KNOB, f);
        }
        a.start();
        a.read("README.md");
    }

    fn sql_i64(&self, query: &str) -> i64 {
        let r = self.mascc(&["store", "path"]);
        let db = rusqlite::Connection::open_with_flags(r.stdout.trim(), rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        db.query_row(query, [], |r| r.get(0)).unwrap()
    }

    /// The last entry of host `of` this store has.
    fn last_of(&self, of: &str) -> i64 {
        self.sql_i64(&format!("SELECT COALESCE(MAX(seq), 0) FROM event_log WHERE host = '{of}'"))
    }

    fn status_json(&self) -> Value {
        let r = self.mascc(&["status", "--json"]);
        assert_eq!(r.code, 0, "{}", r.stderr);
        serde_json::from_str(&r.stdout).unwrap()
    }
}

fn applied_of<'v>(r: &'v Value, host: &str) -> Option<&'v Value> {
    r["applied"].as_array().unwrap().iter().find(|a| a["host"] == host)
}

/// ha runs a newer mascc (log format 2); hb reads up to 1, hc is a host of hb's release. hb stops ha's log at its
/// first format-2 batch, says so once per exchange and in status, applies hc's and pushes its own all the same; once hb
/// is upgraded it applies ha's log from that batch on.
#[test]
fn a_batch_of_a_newer_log_format_stops_its_host_s_log_until_the_reader_is_upgraded() {
    let (sb, remote, base) = world();
    let (mut ha, mut hb, hc) = (Host::new(&sb, &remote, "ha"), Host::new(&sb, &remote, "hb"), Host::new(&sb, &remote, "hc"));
    ha.attach(&base, "t-a1");
    let (code, _, err) = ha.sync();
    assert_eq!(code, 0, "{err}");
    let (code, r, err) = hb.sync();
    assert_eq!(code, 0, "{err}");
    let before = ha.last_of("ha");
    assert!(before > 0 && hb.last_of("ha") == before, "hb has ha's format-1 log: {r:#}");

    // hc, of hb's release, works and syncs (before ha's newer batches are out).
    hc.attach(&base, "t-c1");
    let (code, _, err) = hc.sync();
    assert_eq!(code, 0, "{err}");

    // ha upgrades: its next batches are format 2.
    ha.format = Some("2");
    ha.attach(&base, "t-a2");
    let (code, r, err) = ha.sync();
    assert_eq!(code, 0, "{err}");
    let batch = git(&remote, &["show", "refs/mascc/hosts/ha/log:events.jsonl"]);
    assert!(batch.contains(r#""format":"mascc-log/2""#), "{batch}");
    assert_eq!(r["batch"]["from"].as_i64(), Some(before + 1), "{r:#}");
    // A second batch after it, of format 2 too.
    ha.attach(&base, "t-a3");
    ha.sync();
    let newest = ha.last_of("ha");

    hb.attach(&base, "t-b1");
    let (code, r, err) = hb.sync();
    let msg = "host ha writes log format 2; this mascc reads up to 1: upgrade";
    assert_eq!(code, 1, "a log stopped for an upgrade fails the exchange: {r:#} {err}");
    assert_eq!(r["newerLogs"], json!([{"host": "ha", "format": 2, "reads": 1, "from": before + 1}]), "{r:#}");
    assert_eq!(r["errors"], json!([]), "{r:#}");
    assert_eq!(hb.last_of("ha"), before, "nothing of the newer batch applied, nothing after it");
    assert!(applied_of(&r, "ha").is_none(), "{r:#}");
    assert_eq!(applied_of(&r, "hc").and_then(|a| a["last"].as_i64()), Some(hc.last_of("hc")), "hc's log is applied: {r:#}");
    assert_eq!(r["push"], "pushed", "hb's own log goes out: {r:#}");

    // Status says it, text and JSON; and again at the next exchange, which still applies nothing of ha's.
    assert_eq!(hb.status_json()["newerLogs"], json!([{"host": "ha", "format": 2, "reads": 1, "from": before + 1}]));
    let text = hb.mascc(&["status"]);
    assert!(text.stdout.contains(msg), "{}", text.stdout);
    let t = hb.mascc(&["sync", "--once"]);
    assert_eq!(t.code, 1, "{}{}", t.stdout, t.stderr);
    assert_eq!(t.stderr.matches(msg).count(), 1, "said once, not per batch: {}", t.stderr);
    assert!(t.stdout.starts_with("host hb: 0 entries applied"), "{}", t.stdout);
    assert_eq!(hb.last_of("ha"), before);
    // ha, of the newer release, reads hb's format-1 log.
    let (code, r, err) = ha.sync();
    assert_eq!(code, 0, "{r:#} {err}");
    assert_eq!(ha.last_of("hb"), hb.last_of("hb"));

    // hb upgrades: it applies ha's log from the batch it stopped at, both batches, and says nothing more.
    hb.format = Some("2");
    let text = hb.mascc(&["status"]);
    assert!(!text.stdout.contains("writes log format"), "{}", text.stdout);
    let (code, r, err) = hb.sync();
    assert_eq!(code, 0, "{r:#} {err}");
    assert!(!err.contains("log format"), "{err}");
    assert_eq!(r["newerLogs"], json!([]), "{r:#}");
    let a = applied_of(&r, "ha").unwrap_or_else(|| panic!("{r:#}"));
    assert_eq!((a["applied"].as_i64(), a["last"].as_i64()), (Some(newest - before), Some(newest)), "{r:#}");
    assert!(hb.status_json().get("newerLogs").is_none(), "status has no word of it any more");
    assert_eq!(hb.sql_i64("SELECT COUNT(*) FROM txn WHERE host = 'ha'"), 3, "ha's three works are on hb");
}

/// An entry of a kind hb doesn't know, in a format it reads (a newer host added a kind a reader may skip): skipped and
/// counted, the host's log going on past it; and a batch file of a newer format is refused whole by `sync apply`.
#[test]
fn an_entry_of_an_unknown_kind_is_skipped_and_counted_and_a_newer_batch_file_is_refused() {
    let (sb, remote, base) = world();
    let (ha, hb) = (Host::new(&sb, &remote, "ha"), Host::new(&sb, &remote, "hb"));
    ha.attach(&base, "t-a1");
    let r = ha.mascc(&["sync", "export"]);
    assert_eq!(r.code, 0, "{}", r.stderr);
    let mut lines: Vec<Value> = r.stdout.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    let n = lines.len() as i64 - 1;
    assert!(n >= 1, "{}", r.stdout);
    // A `future` entry after the first, the rest renumbered after it.
    let future = json!({"host": "ha", "seq": 2, "hlc": lines[1]["hlc"], "ts": lines[1]["ts"], "kind": "future", "work": null, "body": {"what": "a later release's"}});
    lines.insert(2, future);
    for (i, l) in lines.iter_mut().enumerate().skip(1) {
        l["seq"] = json!(i);
    }
    lines[0]["to"] = json!(n + 1);
    lines[0]["entries"] = json!(n + 1);
    let text: String = lines.iter().map(|l| format!("{l}\n")).collect();

    // A newer format of the same batch: refused, nothing applied.
    let newer = text.replacen("mascc-log/1", "mascc-log/2", 1);
    let newer_file = sb.base.join("newer.jsonl");
    fs::write(&newer_file, &newer).unwrap();
    let r = hb.mascc(&["sync", "apply", newer_file.s()]);
    assert_eq!(r.code, 1, "{}{}", r.stdout, r.stderr);
    assert!(r.stderr.contains("host ha writes log format 2; this mascc reads up to 1: upgrade"), "{}", r.stderr);
    assert_eq!(hb.last_of("ha"), 0);

    let file = sb.base.join("batch.jsonl");
    fs::write(&file, &text).unwrap();
    let r = hb.mascc(&["sync", "apply", file.s(), "--json"]);
    assert_eq!(r.code, 0, "{}{}", r.stdout, r.stderr);
    let v: Value = serde_json::from_str(&r.stdout).unwrap();
    assert_eq!(v["batches"], json!([{"host": "ha", "applied": n, "skipped": 0, "last": n + 1, "unknown": 1}]), "{v:#}");
    assert_eq!(hb.sql_i64("SELECT COUNT(*) FROM txn WHERE host = 'ha'"), 1, "the known entries were applied");
    // Applied again: every entry, the unknown one too, was applied before.
    let r = hb.mascc(&["sync", "apply", file.s()]);
    assert_eq!(r.code, 0, "{}", r.stderr);
    assert!(r.stdout.contains(&format!("host ha: 0 applied, {} applied before; last applied {}", n + 1, n + 1)), "{}", r.stdout);
}
