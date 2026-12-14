//! Conformance: distributed coordination's log (spec/distributed.md). Every host owns a log of the events its store
//! records (`mascc sync export`), and every store is the merge of all logs (`mascc sync apply`). Two hosts here are
//! two state directories (`MASCC_HOME`) with their own `MASCC_MACHINE`, on one repository; a third sandbox runs the
//! same steps on one machine, and the hosts' stores must say the same: the same works, accesses and warnings, and the
//! same warning ids on both hosts.

use std::fs;
use std::path::PathBuf;

use mascc_conformance::*;
use serde_json::{json, Value};

const BILLING: &str = "def charge(amount):\n    return amount * 100\n\n\ndef refund(amount):\n    return -charge(amount)\n";
const NOTES: &str = "rates\nthe rate is 100\nrefunds are negative\n";
const FILES: &[(&str, &str)] = &[("src/billing.py", BILLING), ("src/app.py", "def foo(a):\n    return a * 2\n"), ("docs/notes.txt", NOTES), ("README.md", "# demo\n")];

fn sandbox() -> Sandbox {
    Sandbox::with(RepoOptions::new().files(FILES).workspaces(&["a", "b"]))
}

/// A host: its own state directory and machine, on the sandbox's repository.
struct Host<'a> {
    sb: &'a Sandbox,
    name: &'static str,
    home: PathBuf,
}

impl<'a> Host<'a> {
    fn new(sb: &'a Sandbox, name: &'static str) -> Host<'a> {
        let home = sb.base.join(format!("host-{name}")).join(".mascc");
        fs::create_dir_all(&home).unwrap();
        let h = Host { sb, name, home };
        let r = h.mascc(&["setup"]);
        assert_eq!(r.code, 0, "setup on {name}: {}{}", r.stdout, r.stderr);
        h
    }

    fn env(&self) -> [(&str, &str); 2] {
        [(env::HOME, self.home.s()), (env::MACHINE, self.name)]
    }

    fn mascc(&self, args: &[&str]) -> Run {
        self.sb.mascc_with(args, &self.sb.main, None, &self.env())
    }

    fn agent(&self, session: &str, ws: &str) -> ClaudeAgent<'a> {
        ClaudeAgent::new(self.sb, session, self.sb.wt(ws)).env(env::HOME, self.home.s()).env(env::MACHINE, self.name)
    }

    fn store(&self) -> PathBuf {
        let r = self.mascc(&["store", "path"]);
        assert_eq!(r.code, 0, "{}", r.stderr);
        PathBuf::from(r.stdout.trim())
    }

    fn sql(&self, query: &str) -> Vec<Value> {
        sql_at(&self.store(), query)
    }

    /// This host's log after `since`, as a batch file.
    fn export(&self, since: i64) -> PathBuf {
        let file = self.sb.base.join(format!("{}-{since}.jsonl", self.name));
        let r = self.mascc(&["sync", "export", "--since", &since.to_string(), "--out", file.s(), "--json"]);
        assert_eq!(r.code, 0, "export on {}: {}{}", self.name, r.stdout, r.stderr);
        file
    }

    /// Apply a batch; its JSON report.
    fn apply(&self, file: &PathBuf) -> Value {
        let r = self.mascc(&["sync", "apply", file.s(), "--json"]);
        assert_eq!(r.code, 0, "apply on {}: {}{}", self.name, r.stdout, r.stderr);
        serde_json::from_str(&r.stdout).unwrap()
    }

    /// The last entry of this host's own log.
    fn last_seq(&self) -> i64 {
        self.sql(&format!("SELECT COALESCE(MAX(seq), 0) AS n FROM event_log WHERE host = '{}'", self.name))[0]["n"].as_i64().unwrap()
    }
}

fn sql_at(store: &std::path::Path, query: &str) -> Vec<Value> {
    let db = rusqlite::Connection::open_with_flags(store, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    let mut st = db.prepare(query).unwrap_or_else(|e| panic!("{query}: {e}"));
    let names: Vec<String> = st.column_names().map(|s| s.to_string()).collect();
    let rows = st
        .query_map([], |r| {
            let mut o = serde_json::Map::new();
            for (i, n) in names.iter().enumerate() {
                let v = match r.get_ref(i)? {
                    rusqlite::types::ValueRef::Null => Value::Null,
                    rusqlite::types::ValueRef::Integer(x) => json!(x),
                    rusqlite::types::ValueRef::Real(x) => json!(x),
                    rusqlite::types::ValueRef::Text(t) => json!(String::from_utf8_lossy(t)),
                    rusqlite::types::ValueRef::Blob(_) => Value::Null,
                };
                o.insert(n.clone(), v);
            }
            Ok(Value::Object(o))
        })
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    rows
}

/// What must be the same in every store: the works (by branch), their accesses, and the warnings queued (who is told
/// about whom, of what, and whether it was delivered). Not the peeks a delivered warning makes: a warning shows another
/// host's code only once its content travels (wip commits, `sync.content: full`, spec/distributed.md), which a batch
/// file does not carry.
fn facts(store: &std::path::Path) -> Value {
    let works = sql_at(store, "SELECT branch, status, task_key FROM txn ORDER BY branch");
    let accesses = sql_at(
        store,
        "SELECT t.branch, r.path, a.mode, a.line_start, a.line_end, a.old_start, a.old_end, a.version_before, a.version_after
           FROM access a JOIN call c ON c.id = a.call_id JOIN txn t ON t.id = c.txn_id LEFT JOIN resource r ON r.id = a.resource_id
          WHERE a.mode != 'peek' ORDER BY t.branch, c.ts_pre, r.path, a.mode, a.line_start",
    );
    let warnings = sql_at(
        store,
        "SELECT rt.branch AS recipient, st.branch AS source, n.kind, n.path, n.recipient_session AS session, n.delivered_at IS NOT NULL AS delivered
           FROM notification n LEFT JOIN txn rt ON rt.id = n.recipient_txn LEFT JOIN txn st ON st.id = n.source_txn
          ORDER BY recipient, source, n.kind, n.path, session",
    );
    json!({ "works": works, "accesses": accesses, "warnings": warnings })
}

fn ids(feed: &Value) -> Vec<String> {
    let mut v: Vec<String> = feed["works"].as_array().unwrap().iter().flat_map(|w| w["warnings"].as_array().unwrap().iter().map(|x| x["id"].as_str().unwrap().to_string())).collect();
    v.sort();
    v
}

/// Two hosts work on the same lines; each exports its log and applies the other's. Each store ends with what one
/// machine has after the same steps: both works, every access, and each side's warning about the other (delivered
/// where its agent was told); and both hosts name each warning with the same id.
#[test]
fn two_hosts_exchange_logs_and_each_store_says_what_one_machine_says() {
    let sb = sandbox();
    if kinds::skip_if_clone(&sb, "a", "the hosts' agents work in git worktrees of one repository") || kinds::skip_if_clone(&sb, "b", "as for a") {
        return;
    }
    let (ha, hb) = (Host::new(&sb, "ha"), Host::new(&sb, "hb"));
    let (alice, bob) = (ha.agent("s-alice", "a"), hb.agent("s-bob", "b"));
    // The same steps on one machine.
    let one = sandbox();
    let (alice1, bob1) = (ClaudeAgent::new(&one, "s-alice", one.wt("a")), ClaudeAgent::new(&one, "s-bob", one.wt("b")));

    // 1. Alice, on ha, reads and changes charge().
    for a in [&alice, &alice1] {
        a.start();
        a.read("src/billing.py");
        a.edit("src/billing.py", "return amount * 100", "return amount * 101");
    }
    // ha's log reaches hb.
    let batch = ha.export(0);
    let r = hb.apply(&batch);
    assert_eq!(r["batches"][0]["host"], "ha", "{r:#}");
    assert_eq!(r["batches"][0]["applied"].as_i64(), Some(ha.last_seq()), "{r:#}");
    // Applied again: nothing new.
    let again = hb.apply(&batch);
    assert_eq!((again["batches"][0]["applied"].as_i64(), again["batches"][0]["skipped"].as_i64()), (Some(0), Some(ha.last_seq())), "{again:#}");

    // 2. Bob, on hb, changes the same line: told about Alice's work at once, as on one machine.
    let b_told = {
        bob.start();
        bob.read("src/billing.py");
        bob.edit("src/billing.py", "return amount * 100", "return amount * 102").context
    };
    let b1_told = {
        bob1.start();
        bob1.read("src/billing.py");
        bob1.edit("src/billing.py", "return amount * 100", "return amount * 102").context
    };
    assert!(b1_told.contains("src/billing.py"), "one machine tells Bob: {b1_told}");
    assert!(b_told.contains("src/billing.py"), "hb tells Bob of ha's work as one machine does: {b_told}\n(one machine: {b1_told})");

    // hb's log reaches ha; Alice's next step tells her of Bob's change, as on one machine.
    let ha_from = ha.last_seq();
    hb_to_ha(&ha, &hb, 0);
    // Alice's warning about Bob's change waits for her next step: on both hosts, the same id.
    let feed = |h: &Host| {
        let r = h.mascc(&["findings", "--all", "--json"]);
        assert_eq!(r.code, 0, "{}", r.stderr);
        serde_json::from_str::<Value>(&r.stdout).unwrap()
    };
    let (ia, ib) = (ids(&feed(&ha)), ids(&feed(&hb)));
    assert!(!ia.is_empty(), "Alice has a warning queued on ha");
    assert_eq!(ia, ib, "the same warnings, the same ids, on both hosts (works without a task key are named by their global id)");
    let a_told = alice.read("src/app.py").context;
    let a1_told = alice1.read("src/app.py").context;
    assert!(a1_told.contains("src/billing.py"), "one machine tells Alice: {a1_told}");
    assert!(a_told.contains("src/billing.py"), "ha tells Alice of hb's work: {a_told}\n(one machine: {a1_told})");
    // ha's new entries (Alice's read, and that she was told) reach hb.
    let r = hb.apply(&ha.export(ha_from));
    assert!(r["batches"][0]["applied"].as_i64().unwrap() > 0, "{r:#}");

    // Every store: the same works, accesses and warnings as one machine.
    let (fa, fb, f1) = (facts(&ha.store()), facts(&hb.store()), facts(&one.store_path()));
    assert_eq!(fa, f1, "ha's store and one machine's");
    assert_eq!(fb, f1, "hb's store and one machine's");
    assert!(f1["warnings"].as_array().unwrap().iter().any(|w| w["recipient"] == "a" && w["delivered"] == 1), "{f1:#}");

    // Global work ids: each work is (its host, its id there) in both stores.
    let works = |h: &Host| h.sql("SELECT branch, host, host_id FROM txn ORDER BY branch");
    assert_eq!(works(&ha), works(&hb));
    assert_eq!(works(&ha).iter().map(|w| w["host"].as_str().unwrap().to_string()).collect::<Vec<_>>(), vec!["ha", "hb"]);
    // Every entry carries a hybrid logical clock; hb's clock is past every entry of ha it applied.
    let clocks = hb.sql("SELECT host, MAX(hlc) AS hlc FROM event_log GROUP BY host ORDER BY host");
    assert_eq!(clocks.len(), 2, "{clocks:?}");
    let hb_clock = hb.sql("SELECT hlc FROM revision")[0]["hlc"].as_i64().unwrap();
    assert!(clocks.iter().all(|c| c["hlc"].as_i64().unwrap() <= hb_clock), "{clocks:?} vs {hb_clock}");
    assert!(hb.sql("SELECT COUNT(*) AS n FROM event_log WHERE hlc <= 0")[0]["n"] == 0);
}

/// hb's log after `since`, applied on ha.
fn hb_to_ha(ha: &Host, hb: &Host, since: i64) {
    let r = ha.apply(&hb.export(since));
    assert_eq!(r["batches"][0]["host"], "hb", "{r:#}");
}

/// With task keys, a warning's id is made of them, so it is the same on every host and on one machine: in the answer
/// of the hook that tells it, and in the feed of the work it waits for. (A text file: its place is its lines, which the
/// log carries; a place judged by symbols needs the other host's content, which travels with wip commits.)
#[test]
fn a_warning_between_tasks_has_the_same_id_on_every_host_and_on_one_machine() {
    let sb = sandbox();
    if kinds::skip_if_clone(&sb, "a", "the hosts' agents work in git worktrees of one repository") || kinds::skip_if_clone(&sb, "b", "as for a") {
        return;
    }
    let (ha, hb) = (Host::new(&sb, "ha"), Host::new(&sb, "hb"));
    let alice = ha.agent("s-alice", "a").env(env::TASK, "t/alice");
    let bob = hb.agent("s-bob", "b").env(env::TASK, "t/bob").env("MASCC_ANSWER", "full");
    let one = sandbox();
    let alice1 = ClaudeAgent::new(&one, "s-alice", one.wt("a")).env(env::TASK, "t/alice");
    let bob1 = ClaudeAgent::new(&one, "s-bob", one.wt("b")).env(env::TASK, "t/bob").env("MASCC_ANSWER", "full");
    for a in [&alice, &alice1] {
        a.start();
        a.edit("docs/notes.txt", "the rate is 100", "the rate is 101");
    }
    hb.apply(&ha.export(0));
    // Bob changes the same line: his hook tells him, with the same ids on hb and on one machine.
    let told = |b: &ClaudeAgent| {
        b.start();
        let r = b.edit("docs/notes.txt", "the rate is 100", "the rate is 102");
        let mut v: Vec<String> = std::iter::once(&r.pre)
            .chain(r.post.as_ref())
            .filter_map(|h| serde_json::from_str::<Value>(&h.stdout).ok())
            .flat_map(|a| a["mascc"]["warnings"].as_array().cloned().unwrap_or_default())
            .map(|w| w["id"].as_str().unwrap().to_string())
            .collect();
        v.sort();
        v
    };
    let (on_hb, on_one) = (told(&bob), told(&bob1));
    assert!(!on_one.is_empty(), "Bob changed what Alice changed: a warning");
    assert_eq!(on_hb, on_one, "Bob's warnings: hb and one machine");
    // Alice's warning about Bob waits for her next step: the same id in the feed of ha, hb and one machine.
    ha.apply(&hb.export(0));
    let feed = |run: Run| {
        assert_eq!(run.code, 0, "{}", run.stderr);
        ids(&json!({ "works": [serde_json::from_str::<Value>(&run.stdout).unwrap()] }))
    };
    let on_a = feed(ha.mascc(&["findings", "--task", "t/alice", "--json"]));
    let on_b = feed(hb.mascc(&["findings", "--task", "t/alice", "--json"]));
    let on_one = feed(one.mascc(&["findings", "--task", "t/alice", "--json"], &one.main));
    assert!(!on_one.is_empty(), "Alice is told of Bob's change at her next step");
    assert_eq!(on_a, on_one, "ha and one machine");
    assert_eq!(on_b, on_one, "hb and one machine");
}

/// An abort on one host reaches the other through its log: the work's state and events, as its host
/// recorded them. The other host never changes a work that is not its own: its lease does not expire there, and only
/// its host's log ends it.
#[test]
fn an_abort_on_one_host_reaches_the_other_and_only_the_log_changes_a_foreign_work() {
    let sb = sandbox();
    if kinds::skip_if_clone(&sb, "a", "the hosts' agents work in git worktrees of one repository") || kinds::skip_if_clone(&sb, "b", "as for a") {
        return;
    }
    let (ha, hb) = (Host::new(&sb, "ha"), Host::new(&sb, "hb"));
    let alice = ha.agent("s-alice", "a");
    alice.start();
    alice.edit("src/app.py", "return a * 2", "return a * 3");
    hb.apply(&ha.export(0));
    let state = |h: &Host| h.sql("SELECT status, (SELECT group_concat(kind, ',') FROM (SELECT kind FROM txn_event e WHERE e.txn_id = t.id ORDER BY e.id)) AS events FROM txn t WHERE branch = 'a'");
    assert_eq!(state(&hb), state(&ha));
    // hb's clock passes far beyond the work's lease: hb does not expire ha's work (ha's clock decides).
    let later = (4_102_444_800_000i64).to_string(); // 2100-01-01
    let r = hb.sb.mascc_with(&["status", "--json"], &hb.sb.main, None, &[(env::HOME, hb.home.s()), (env::MACHINE, "hb"), ("MASCC_NOW", later.as_str())]);
    assert_eq!(r.code, 0, "{}", r.stderr);
    assert_eq!(state(&hb), state(&ha), "no expiry of another host's work");
    // Alice aborts on ha; hb learns it from ha's log.
    let since = ha.last_seq();
    let r = ha.sb.mascc_with(&["abort", "--json"], sb.wt("a"), None, &ha.env());
    assert_eq!(r.code, 0, "abort: {}{}", r.stdout, r.stderr);
    hb.apply(&ha.export(since));
    let (a, b) = (state(&ha), state(&hb));
    assert_eq!(a[0]["status"], "aborted", "{a:?}");
    assert_eq!(b, a);
}

#[test]
fn a_batch_is_applied_in_order_and_never_to_its_own_host() {
    let sb = sandbox();
    if kinds::skip_if_clone(&sb, "a", "the hosts' agents work in git worktrees of one repository") {
        return;
    }
    let (ha, hb) = (Host::new(&sb, "ha"), Host::new(&sb, "hb"));
    let alice = ha.agent("s-alice", "a");
    alice.start();
    alice.read("src/app.py");
    let first = ha.export(0);
    let n = ha.last_seq();
    alice.edit("src/app.py", "return a * 2", "return a * 3");
    let second = ha.export(n);
    // ha's own log is not applied to ha.
    let own = ha.mascc(&["sync", "apply", first.s()]);
    assert_eq!(own.code, 1, "{}{}", own.stdout, own.stderr);
    assert!(own.stderr.contains("own host"), "{}", own.stderr);
    // The second batch before the first: a gap, nothing applied.
    let gap = hb.mascc(&["sync", "apply", second.s()]);
    assert_eq!(gap.code, 1, "{}{}", gap.stdout, gap.stderr);
    assert!(gap.stderr.contains("does not follow"), "{}", gap.stderr);
    assert_eq!(hb.sql("SELECT COUNT(*) AS n FROM event_log WHERE host = 'ha'")[0]["n"], 0);
    // In order: both.
    let r = hb.mascc(&["sync", "apply", first.s(), second.s(), "--json"]);
    assert_eq!(r.code, 0, "{}{}", r.stdout, r.stderr);
    assert_eq!(hb.sql("SELECT MAX(seq) AS n FROM event_log WHERE host = 'ha'")[0]["n"].as_i64(), Some(ha.last_seq()));
    // A file that is not a batch.
    fs::write(sb.base.join("junk.jsonl"), "{\"format\": \"other\"}\n").unwrap();
    let junk = hb.mascc(&["sync", "apply", sb.base.join("junk.jsonl").s()]);
    assert_eq!(junk.code, 1);
    assert!(junk.stderr.contains("not a batch"), "{}", junk.stderr);
    // Usage.
    assert_eq!(hb.mascc(&["sync", "bogus"]).code, 1);
    assert_eq!(hb.mascc(&["sync", "--refs-out", "x"]).code, 1, "--refs-out without --once");
    assert_eq!(hb.mascc(&["sync", "apply"]).code, 1);
    assert_eq!(hb.mascc(&["sync", "export", "--since", "x"]).code, 1);
    // The batch's lines: a header, then entries of ha in order, each with its clock.
    let text = fs::read_to_string(&first).unwrap();
    let lines: Vec<Value> = text.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    assert_eq!((lines[0]["format"].as_str(), lines[0]["host"].as_str(), lines[0]["from"].as_i64()), (Some("mascc-log/1"), Some("ha"), Some(1)), "{:#}", lines[0]);
    for (i, e) in lines[1..].iter().enumerate() {
        assert_eq!((e["host"].as_str(), e["seq"].as_i64()), (Some("ha"), Some(i as i64 + 1)), "{e:#}");
        assert!(e["hlc"].as_i64().unwrap() > 0 && ["hook", "txn"].contains(&e["kind"].as_str().unwrap()), "{e:#}");
    }
    assert!(lines.iter().any(|e| e["kind"] == "hook" && e["body"]["workspace"]["machine"] == "ha"), "{text}");
}

/// A landing on one host reaches the other through its log: the work is landed there too, and the other host's open
/// works are told what the new target means for them, as on one machine.
#[test]
fn a_landing_on_one_host_reaches_the_other_and_tells_its_works() {
    let sb = sandbox();
    if kinds::skip_if_clone(&sb, "a", "the hosts' agents work in git worktrees of one repository") || kinds::skip_if_clone(&sb, "b", "as for a") {
        return;
    }
    let (ha, hb) = (Host::new(&sb, "ha"), Host::new(&sb, "hb"));
    let (alice, bob) = (ha.agent("s-alice", "a"), hb.agent("s-bob", "b"));
    let one = sandbox();
    let (alice1, bob1) = (ClaudeAgent::new(&one, "s-alice", one.wt("a")), ClaudeAgent::new(&one, "s-bob", one.wt("b")));
    for (a, b) in [(&alice, &bob), (&alice1, &bob1)] {
        a.start();
        a.edit("src/app.py", "return a * 2", "return a * 3");
        b.start();
        b.read("src/app.py");
    }
    hb.apply(&ha.export(0));
    ha.apply(&hb.export(0));
    let since = ha.last_seq();
    let land = |s: &Sandbox, env: &[(&str, &str)]| {
        git(s.wt("a"), &["commit", "-qam", "alice's change"]);
        let r = s.mascc_with(&["land", "--json"], s.wt("a"), None, env);
        assert_eq!(r.code, 0, "land: {}{}", r.stdout, r.stderr);
    };
    land(&sb, &ha.env());
    land(&one, &[]);
    hb.apply(&ha.export(since));
    let state = |store: &std::path::Path| sql_at(store, "SELECT branch, status FROM txn ORDER BY branch");
    assert_eq!(state(&hb.store()), state(&one.store_path()), "Alice's work landed on hb too");
    assert_eq!(state(&ha.store()), state(&one.store_path()));
    let told = |store: &std::path::Path| {
        sql_at(
            store,
            "SELECT n.kind, n.path FROM notification n JOIN txn t ON t.id = n.recipient_txn JOIN txn s ON s.id = n.source_txn WHERE t.branch = 'b' AND s.branch = 'a' ORDER BY n.kind, n.path",
        )
    };
    let on_one = told(&one.store_path());
    assert!(!on_one.is_empty(), "one machine tells Bob of Alice's landing");
    assert_eq!(told(&hb.store()), on_one, "hb tells Bob as one machine does");
}
