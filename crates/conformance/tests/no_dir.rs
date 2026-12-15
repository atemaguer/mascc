//! Conformance: a work attached with no directory (spec/hooks.md §12 "A work with no directory", spec/store.md §7.4,
//! spec/distributed.md §11 item 6). The agent works in a sandbox mascc can't read: its host attaches the task with
//! `--no-dir`, passes the agent's events through the generic hook with paths relative to the sandbox's checkout, and
//! sends the work's state (each changed file's blob ids and hunks against the base, from one command run in the
//! sandbox) with the posts that write, and the version a read read. Here the sandbox is a clone of the repository in a
//! directory mascc is never told of, made unreadable (mode 000) while mascc runs: whatever mascc knows of it came
//! from the events.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use mascc_conformance::*;
use serde_json::{json, Map, Value};

const WORDS: &str = "alpha\nbravo\ncharlie\ndelta\necho\nfoxtrot\ngolf\nhotel\n";
const BILLING: &str = "def charge(amount):\n    return amount * 100\n\n\ndef refund(amount):\n    return -charge(amount)\n";

fn sandbox() -> Sandbox {
    Sandbox::with(RepoOptions::new().files(&[("docs/words.txt", WORDS), ("src/billing.py", BILLING), ("README.md", "# demo\n")]).workspaces(&["c"]))
}

/// The sandbox of one attempt: a clone of the repository at main, under a directory only the test knows.
struct Hidden {
    parent: PathBuf,
    dir: PathBuf,
    base: String,
}

impl Hidden {
    fn new(sb: &Sandbox, name: &str) -> Hidden {
        let parent = sb.base.join(format!("sandbox-{name}"));
        fs::create_dir_all(&parent).unwrap();
        let dir = parent.join("checkout");
        git(&sb.base, &["clone", "-q", sb.main.s(), dir.s()]);
        Hidden { parent, base: git(&sb.main, &["rev-parse", "main"]), dir }
    }

    fn change(&self, from: &str, to: &str) {
        self.change_in("docs/words.txt", from, to)
    }

    fn change_in(&self, rel: &str, from: &str, to: &str) {
        let p = self.dir.join(rel);
        let t = fs::read_to_string(&p).unwrap();
        assert!(t.contains(from), "{rel} has {from:?}");
        fs::write(&p, t.replacen(from, to, 1)).unwrap();
    }

    fn blob(&self, rel: &str) -> String {
        git(&self.dir, &["hash-object", rel])
    }

    /// The work's state, as the host reads it at capture: one command in the sandbox (`git diff -U0 --full-index`
    /// against the base, new files included through a throwaway index), turned into `state`.
    fn state(&self) -> Value {
        let index = self.parent.join("index.tmp");
        fs::copy(self.dir.join(".git/index"), &index).unwrap();
        let env = [("GIT_INDEX_FILE", index.s())];
        let run = |args: &[&str]| {
            let o = std::process::Command::new("git").args(args).current_dir(&self.dir).envs(env).output().unwrap();
            assert!(o.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&o.stderr));
            String::from_utf8_lossy(&o.stdout).into_owned()
        };
        run(&["add", "-A", "-N"]);
        let diff = run(&["-c", "core.quotePath=false", "diff", "--no-renames", "--full-index", "-U0", "--no-color", &self.base]);
        let _ = fs::remove_file(&index);
        parse_diff(&diff)
    }

    /// Run `f` with the sandbox unreadable: mascc can't have read it.
    fn hidden<T>(&self, f: impl FnOnce() -> T) -> T {
        fs::set_permissions(&self.parent, fs::Permissions::from_mode(0o000)).unwrap();
        let out = f();
        fs::set_permissions(&self.parent, fs::Permissions::from_mode(0o755)).unwrap();
        out
    }
}

/// `git diff -U0 --full-index` output as `state`: per file its path, blob ids at the base and now (null for a side
/// that is all zeros) and `[oldStart, oldCount, newStart, newCount]` per hunk.
fn parse_diff(diff: &str) -> Value {
    let zero = |o: &str| if o.bytes().all(|b| b == b'0') { Value::Null } else { json!(o) };
    let mut files: Vec<Map<String, Value>> = vec![];
    for line in diff.lines() {
        if let Some(rest) = line.strip_prefix("diff --git a/") {
            let path = rest.split(" b/").next().unwrap();
            let mut f = Map::new();
            f.insert("path".into(), json!(path));
            f.insert("hunks".into(), json!([]));
            files.push(f);
        } else if let (Some(ids), Some(f)) = (line.strip_prefix("index "), files.last_mut()) {
            let (a, b) = ids.split_whitespace().next().unwrap().split_once("..").unwrap();
            f.insert("base".into(), zero(a));
            f.insert("blob".into(), zero(b));
        } else if let (Some(h), Some(f)) = (line.strip_prefix("@@ -"), files.last_mut()) {
            let nums: Vec<&str> = h.split(" @@").next().unwrap().split(" +").collect();
            let side = |s: &str| {
                let mut it = s.split(',');
                let start: i64 = it.next().unwrap().parse().unwrap();
                (start, it.next().map(|c| c.parse::<i64>().unwrap()).unwrap_or(1))
            };
            let ((os, oc), (ns, nc)) = (side(nums[0]), side(nums[1]));
            f["hunks"].as_array_mut().unwrap().push(json!([os, oc, ns, nc]));
        } else if let (true, Some(f)) = (line.starts_with("Binary files"), files.last_mut()) {
            f.insert("hunks".into(), Value::Null);
        }
    }
    Value::Array(files.into_iter().map(Value::Object).collect())
}

/// Attach `task` with no directory (agent `builder`): the attach's JSON.
fn attach_no_dir(sb: &Sandbox, h: &Hidden, task: &str, env: &[(&str, &str)]) -> Value {
    let r = sb.mascc_with(&["workspace", "attach", "--no-dir", "--repo", sb.main.s(), "--base", &h.base, "--task", task, "--agent", "builder", "--json"], &sb.base, None, env);
    assert_eq!(r.code, 0, "attach: {}{}", r.stdout, r.stderr);
    serde_json::from_str(&r.stdout).unwrap()
}

/// The host's side of one attempt: generic events with paths relative to the checkout, no `cwd`.
struct Host<'a> {
    sb: &'a Sandbox,
    h: &'a Hidden,
    session: String,
    env: Vec<(String, String)>,
    seq: std::cell::Cell<u32>,
}

impl<'a> Host<'a> {
    fn new(sb: &'a Sandbox, h: &'a Hidden, session: &str, id: &str, task: &str, extra: &[(&str, &str)]) -> Self {
        let mut env: Vec<(String, String)> = [("MASCC_REPO", sb.main.s()), ("MASCC_WORKSPACE", id), (env::TASK, task), (env::AGENT, "builder"), ("MASCC_STRICT", "1")].iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        env.extend(extra.iter().map(|(k, v)| (k.to_string(), v.to_string())));
        Host { sb, h, session: session.into(), env, seq: Default::default() }
    }

    fn send(&self, mut ev: Map<String, Value>) -> Value {
        ev.insert("session".into(), json!(self.session));
        let mut env: Vec<(&str, &str)> = vec![(env::HOOK_MARKER, "1")];
        env.extend(self.env.iter().map(|(k, v)| (k.as_str(), v.as_str())));
        let r = self.h.hidden(|| self.sb.mascc_with(&["hook", "--agent", "generic"], &self.sb.base, Some(&Value::Object(ev.clone()).to_string()), &env));
        assert_eq!((r.code, r.stderr.as_str()), (0, ""), "{ev:?}");
        serde_json::from_str(&r.stdout).unwrap_or_else(|e| panic!("not JSON ({e}): {}", r.stdout))
    }

    fn event(&self, name: &str, extra: Value) -> Vec<Value> {
        let mut ev = extra.as_object().cloned().unwrap_or_default();
        ev.insert("event".into(), json!(name));
        self.send(ev)["warnings"].as_array().cloned().unwrap_or_default()
    }

    /// A call: its pre, `run` (in the sandbox), its post with `post` added (the state, read after the call). The
    /// warnings both answers delivered.
    fn call(&self, fields: Value, run: impl FnOnce(), post: impl FnOnce() -> Value) -> Vec<Value> {
        self.seq.set(self.seq.get() + 1);
        let mut ev = fields.as_object().cloned().unwrap();
        ev.insert("call".into(), json!(format!("{}-{}", self.session, self.seq.get())));
        ev.insert("event".into(), json!("pre"));
        let mut out = self.send(ev.clone())["warnings"].as_array().cloned().unwrap_or_default();
        run();
        ev.insert("event".into(), json!("post"));
        ev.extend(post().as_object().cloned().unwrap_or_default());
        out.extend(self.send(ev)["warnings"].as_array().cloned().unwrap_or_default());
        out
    }

    /// The agent edits `from` into `to` and the host reports the state after it.
    fn write(&self, from: &str, to: &str) -> Vec<Value> {
        self.write_in("docs/words.txt", from, to)
    }

    fn write_in(&self, rel: &str, from: &str, to: &str) -> Vec<Value> {
        self.call(json!({"tool": "write", "name": "edit", "paths": [rel]}), || self.h.change_in(rel, from, to), || json!({ "state": self.h.state() }))
    }
}

fn accesses(sb: &Sandbox, ws: &str, mode: &str) -> Vec<Value> {
    sb.sql(
        "SELECT r.path, a.line_start, a.line_end, a.old_start, a.old_end, a.version_before, a.version_after FROM access a JOIN resource r ON r.id = a.resource_id
          WHERE a.workspace_id = ? AND a.mode = ? ORDER BY a.id",
        &[json!(ws), json!(mode)],
    )
}

/// A write's (line_start, line_end, old_start, old_end).
type Lines = (Option<i64>, Option<i64>, Option<i64>, Option<i64>);

fn lines(a: &Value) -> Lines {
    (a["line_start"].as_i64(), a["line_end"].as_i64(), a["old_start"].as_i64(), a["old_end"].as_i64())
}

/// Spec hooks.md §12 "A work with no directory": a work attached with `--no-dir`, whose events name paths relative to
/// its sandbox's checkout and whose writing posts carry its state. Its reads are recorded at the version read (given,
/// else the state's, else the base's); its writes at the lines its state changed since the state before, with blob ids;
/// against a Claude Code edit of the same line each side is told one same-lines conflict, and a later write of
/// another line is that line alone. The sandbox is never read: it is unreadable while mascc runs.
#[test]
fn a_work_with_no_directory_is_judged_from_its_hosts_state() {
    let sb = sandbox();
    if kinds::skip_if_clone(&sb, "c", "the other agent works in a git worktree") {
        return;
    }
    let h = Hidden::new(&sb, "a");
    let at = attach_no_dir(&sb, &h, "sbx/a", &[]);
    assert_eq!(at["no_dir"], true, "{at:#}");
    let id = at["id"].as_str().unwrap().to_string();
    assert!(!Path::new(at["dir"].as_str().unwrap()).exists(), "its root is a path mascc never makes: {at:#}");
    let a = Host::new(&sb, &h, "sbx-a-1", &id, "sbx/a", &[]);
    let bob = ClaudeAgent::new(&sb, "s-bob", sb.wt("c")).env("MASCC_ANSWER", "full");
    a.event("start", json!({"harness": "Codex"}));
    bob.start();

    // A read with no version: the base's blob. A read with one: that.
    let base_blob = h.blob("docs/words.txt");
    a.call(json!({"tool": "read", "paths": ["docs/words.txt"], "lines": [[1, 4]]}), || {}, || json!({}));
    let r = accesses(&sb, &id, "read");
    assert_eq!((r.len(), r[0]["path"].as_str(), r[0]["line_start"].as_i64(), r[0]["line_end"].as_i64()), (1, Some("docs/words.txt"), Some(1), Some(4)), "{r:#?}");
    assert_eq!(r[0]["version_before"].as_str(), Some(base_blob.as_str()), "read at the base's version");

    // Its write of line 2: the state's lines and blob ids.
    let mut told_a = a.write("bravo", "BRAVO");
    let w = accesses(&sb, &id, "write");
    assert_eq!(w.len(), 1, "{w:#?}");
    assert_eq!(lines(&w[0]), (Some(2), Some(2), Some(2), Some(2)), "{w:#?}");
    assert_eq!((w[0]["version_before"].as_str(), w[0]["version_after"].as_str()), (Some(base_blob.as_str()), Some(h.blob("docs/words.txt").as_str())));

    // Bob changes the same line: told of the sandboxed work's line, a conflict.
    let r = bob.edit("docs/words.txt", "bravo\n", "Bravo\n");
    let told_bob: Vec<Value> = std::iter::once(&r.pre).chain(r.post.as_ref()).filter_map(|x| serde_json::from_str::<Value>(&x.stdout).ok()).flat_map(|v| v["mascc"]["warnings"].as_array().cloned().unwrap_or_default()).collect();
    let c: Vec<&Value> = told_bob.iter().filter(|w| w["severity"] == "conflict").collect();
    assert_eq!(c.len(), 1, "{told_bob:#?}");
    assert_eq!((c[0]["kind"].as_str(), &c[0]["lines"], c[0]["other"]["task"].as_str()), (Some("ww"), &json!([2, 2]), Some("sbx/a")), "{told_bob:#?}");
    // The sandboxed work is told at its next event: the same line.
    told_a.extend(a.event("prompt", json!({})));
    let c: Vec<&Value> = told_a.iter().filter(|w| w["severity"] == "conflict").collect();
    assert_eq!(c.len(), 1, "{told_a:#?}");
    assert_eq!((c[0]["kind"].as_str(), &c[0]["lines"]), (Some("ww"), &json!([2, 2])), "{told_a:#?}");

    // A second write, of line 7: the state is cumulative (two hunks), the call's write is line 7 alone.
    a.write("golf", "GOLF");
    let w = accesses(&sb, &id, "write");
    assert_eq!((w.len(), lines(&w[1])), (2, (Some(7), Some(7), Some(7), Some(7))), "{w:#?}");
    // A read now, with no version: the state's blob; with one given: that one.
    a.call(json!({"tool": "read", "paths": ["docs/words.txt"]}), || {}, || json!({}));
    a.call(json!({"tool": "read", "paths": ["README.md"], "versions": ["0123456789abcdef0123456789abcdef01234567"]}), || {}, || json!({}));
    let r = accesses(&sb, &id, "read");
    assert_eq!(r[1]["version_before"].as_str(), Some(h.blob("docs/words.txt").as_str()), "{r:#?}");
    assert_eq!(r[2]["version_before"].as_str(), Some("0123456789abcdef0123456789abcdef01234567"), "{r:#?}");

    // What mascc says of the work comes from the state: its files, and `prepare --task` against a target that changed
    // its line.
    let st = sb.json(&["status", "--task", "sbx/a", "--json", "--repo", sb.main.s()], &sb.base);
    assert_eq!(st["work"]["paths_written"], json!(["docs/words.txt"]), "{st:#}");
    assert_eq!((st["work"]["attached"]["no_dir"].as_bool(), st["work"]["attached"]["dir_present"].as_bool()), (Some(true), Some(false)), "{st:#}");
    sb.write_file(&sb.main, "docs/words.txt", &WORDS.replace("golf\n", "GOLF!\n"));
    git(&sb.main, &["commit", "-qam", "main changes golf"]);
    let r = sb.mascc(&["prepare", "--task", "sbx/a", "--target", "main", "--json"], &sb.main);
    let p: Value = serde_json::from_str(&r.stdout).unwrap_or_else(|e| panic!("{e}: {}{}", r.stdout, r.stderr));
    let blocking = p["blocking"].as_array().cloned().unwrap_or_default();
    assert!(blocking.iter().any(|f| f["path"] == "docs/words.txt"), "main changed the line the sandboxed work changed: {p:#}");
    // `mascc diff` says what it knows of the sandboxed work: its lines, not its text.
    let d = sb.mascc(&["diff", "--uncommitted", "docs/words.txt"], sb.wt("c"));
    assert!(d.stdout.contains("docs/words.txt: they changed lines 2, 7; its text is in their host's sandbox"), "{}{}", d.stdout, d.stderr);
    assert!(!d.stdout.contains("deleted file"), "{}", d.stdout);
    let d = sb.json(&["diff", "--from", "sbx/a", "--json"], sb.wt("c"));
    assert_eq!(d["works"][0]["files"], json!([{"path": "docs/words.txt", "lines": [[2, 2], [7, 7]], "insertions": null, "deletions": null, "state": "uncommitted", "precision": "lines"}]), "{d:#}");
}

/// Spec hooks.md §12: a post with no `state` in a work with no directory writes the files it names, lines unknown;
/// bad state is the host's bug (exit 2, nothing recorded); `--no-dir` with `<dir>` is wrong usage.
#[test]
fn a_work_with_no_directory_without_state_and_with_bad_state() {
    let sb = sandbox();
    let h = Hidden::new(&sb, "b");
    let both = sb.mascc(&["workspace", "attach", h.dir.s(), "--no-dir", "--repo", sb.main.s(), "--base", &h.base, "--task", "sbx/b"], &sb.base);
    assert_eq!(both.code, 2, "{}{}", both.stdout, both.stderr);
    let rel = sb.mascc(&["workspace", "attach", "--no-dir", "--root", "rel/dir", "--repo", sb.main.s(), "--base", &h.base, "--task", "sbx/b"], &sb.base);
    assert_eq!(rel.code, 2, "{}{}", rel.stdout, rel.stderr);
    let id = attach_no_dir(&sb, &h, "sbx/b", &[])["id"].as_str().unwrap().to_string();
    let a = Host::new(&sb, &h, "sbx-b-1", &id, "sbx/b", &[]);
    a.call(json!({"tool": "write", "paths": ["docs/words.txt"]}), || h.change("bravo", "BRAVO"), || json!({}));
    let w = accesses(&sb, &id, "write");
    assert_eq!((w.len(), lines(&w[0])), (1, (None, None, None, None)), "the file, lines unknown: {w:#?}");
    // One write of two files with the state: each file's lines, once (the state goes with the event, not per path); the
    // earlier write that came with no state is in it too (line 2: a report lost is made up by the next).
    a.call(json!({"tool": "write", "paths": ["docs/words.txt", "src/billing.py"]}), || {
        h.change("golf", "GOLF");
        h.change_in("src/billing.py", "* 100", "* 101");
    }, || json!({ "state": h.state() }));
    let w = accesses(&sb, &id, "write");
    let got: Vec<(String, Lines)> = w[1..].iter().map(|x| (x["path"].as_str().unwrap().to_string(), lines(x))).collect();
    assert_eq!(got, vec![("docs/words.txt".to_string(), (Some(2), Some(2), Some(2), Some(2))), ("docs/words.txt".to_string(), (Some(7), Some(7), Some(7), Some(7))), ("src/billing.py".to_string(), (Some(2), Some(2), Some(2), Some(2)))], "{w:#?}");
    let mut env: Vec<(&str, &str)> = vec![(env::HOOK_MARKER, "1")];
    env.extend(a.env.iter().map(|(k, v)| (k.as_str(), v.as_str())));
    let bad = json!({"event": "post", "session": "sbx-b-1", "tool": "write", "paths": ["docs/words.txt"], "state": [{"path": "docs/words.txt", "base": "zz"}]});
    let r = sb.mascc_with(&["hook", "--agent", "generic"], &sb.base, Some(&bad.to_string()), &env);
    assert_eq!((r.code, r.stdout.as_str()), (2, ""), "{}", r.stderr);
    assert!(r.stderr.starts_with("mascc hook: bad generic event: `state[0]`"), "{}", r.stderr);
}

/// Spec distributed.md §11 item 6: a sandboxed attempt's events reach its host's log like any other. Host ha attaches
/// the work with no directory and passes its events; hb applies ha's log: it has the work's writes at their lines and
/// blob ids, and its own agent, changing the same line, is told one same-lines conflict, as on ha.
#[test]
fn a_sandboxed_attempts_events_reach_another_host_through_the_log() {
    let sb = sandbox();
    if kinds::skip_if_clone(&sb, "c", "the other agent works in a git worktree") {
        return;
    }
    let homes: Vec<PathBuf> = ["ha", "hb"].iter().map(|n| sb.base.join(format!("host-{n}")).join(".mascc")).collect();
    for (home, name) in homes.iter().zip(["ha", "hb"]) {
        fs::create_dir_all(home).unwrap();
        let r = sb.mascc_with(&["setup"], &sb.main, None, &[(env::HOME, home.s()), (env::MACHINE, name)]);
        assert_eq!(r.code, 0, "{}{}", r.stdout, r.stderr);
    }
    let on = |i: usize| [(env::HOME, homes[i].s()), (env::MACHINE, ["ha", "hb"][i])];
    let h = Hidden::new(&sb, "d");
    let id = attach_no_dir(&sb, &h, "sbx/d", &on(0))["id"].as_str().unwrap().to_string();
    let a = Host::new(&sb, &h, "sbx-d-1", &id, "sbx/d", &on(0));
    a.event("start", json!({}));
    a.write("bravo", "BRAVO");
    // ha's log to hb.
    let batch = sb.base.join("ha.jsonl");
    let r = sb.mascc_with(&["sync", "export", "--out", batch.s()], &sb.main, None, &on(0));
    assert_eq!(r.code, 0, "{}{}", r.stdout, r.stderr);
    let r = sb.mascc_with(&["sync", "apply", batch.s(), "--json"], &sb.main, None, &on(1));
    assert_eq!(r.code, 0, "{}{}", r.stdout, r.stderr);
    let store = |i: usize| PathBuf::from(sb.mascc_with(&["store", "path"], &sb.main, None, &on(i)).stdout.trim());
    let writes = |i: usize| {
        let db = rusqlite::Connection::open_with_flags(store(i), rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        let mut st = db.prepare("SELECT r.path, a.line_start, a.line_end, a.version_after FROM access a JOIN resource r ON r.id = a.resource_id WHERE a.mode = 'write' ORDER BY a.id").unwrap();
        st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<i64>>(1)?, r.get::<_, Option<i64>>(2)?, r.get::<_, Option<String>>(3)?))).unwrap().collect::<Result<Vec<_>, _>>().unwrap()
    };
    assert_eq!(writes(1), writes(0), "hb has the sandboxed work's writes as ha recorded them");
    assert_eq!(writes(1), vec![("docs/words.txt".to_string(), Some(2), Some(2), Some(h.blob("docs/words.txt")))]);
    // hb reads the work through the state it applied: its changed lines, not its text.
    let d = sb.mascc_with(&["diff", "--uncommitted", "docs/words.txt"], sb.wt("c"), None, &on(1));
    assert!(d.stdout.contains("docs/words.txt: they changed line 2; its text is in their host's sandbox"), "{}{}", d.stdout, d.stderr);
    // hb's agent changes the same line: one same-lines conflict about the sandboxed work.
    let bob = ClaudeAgent::new(&sb, "s-bob", sb.wt("c")).env(env::HOME, homes[1].s()).env(env::MACHINE, "hb").env("MASCC_ANSWER", "full");
    bob.start();
    let r = bob.edit("docs/words.txt", "bravo\n", "Bravo\n");
    let told: Vec<Value> = std::iter::once(&r.pre).chain(r.post.as_ref()).filter_map(|x| serde_json::from_str::<Value>(&x.stdout).ok()).flat_map(|v| v["mascc"]["warnings"].as_array().cloned().unwrap_or_default()).collect();
    let c: Vec<&Value> = told.iter().filter(|w| w["severity"] == "conflict").collect();
    assert_eq!(c.len(), 1, "{told:#?}");
    assert_eq!((c[0]["kind"].as_str(), &c[0]["lines"], c[0]["other"]["task"].as_str()), (Some("ww"), &json!([2, 2]), Some("sbx/d")), "{told:#?}");
}

/// Spec hooks.md §12 "A work with no directory": a code file whose text is in the sandbox is judged by its lines, never
/// as if it were deleted: another agent's change of another function of it is no conflict, nothing says a definition
/// was removed, and `prepare --task` after the target changed another function has nothing blocking.
#[test]
fn a_code_file_whose_text_is_in_the_sandbox_is_judged_by_lines() {
    let sb = sandbox();
    if kinds::skip_if_clone(&sb, "c", "the other agent works in a git worktree") {
        return;
    }
    let h = Hidden::new(&sb, "e");
    let id = attach_no_dir(&sb, &h, "sbx/e", &[])["id"].as_str().unwrap().to_string();
    let a = Host::new(&sb, &h, "sbx-e-1", &id, "sbx/e", &[("MASCC_ANSWER", "full")]);
    let bob = ClaudeAgent::new(&sb, "s-bob", sb.wt("c")).env("MASCC_ANSWER", "full");
    a.event("start", json!({}));
    bob.start();
    a.call(json!({"tool": "read", "paths": ["src/billing.py"]}), || {}, || json!({}));
    let mut told_a = a.write_in("src/billing.py", "return amount * 100", "return amount * 101");
    assert_eq!(lines(&accesses(&sb, &id, "write")[0]), (Some(2), Some(2), Some(2), Some(2)));
    bob.read("src/billing.py");
    let r = bob.edit("src/billing.py", "return -charge(amount)", "return -charge(amount) or 0");
    let told_bob: Vec<Value> = std::iter::once(&r.pre).chain(r.post.as_ref()).filter_map(|x| serde_json::from_str::<Value>(&x.stdout).ok()).flat_map(|v| v["mascc"]["warnings"].as_array().cloned().unwrap_or_default()).collect();
    told_a.extend(a.event("prompt", json!({})));
    for (who, told) in [("bob", &told_bob), ("the sandboxed work", &told_a)] {
        assert!(told.iter().all(|w| w["severity"] != "conflict"), "{who}: other lines of the file are no conflict: {told:#?}");
        assert!(told.iter().all(|w| !w["text"].as_str().unwrap_or("").contains("removed")), "{who}: nothing was removed: {told:#?}");
    }
    sb.write_file(&sb.main, "src/billing.py", &BILLING.replace("return -charge(amount)", "return -charge(amount) - 1"));
    git(&sb.main, &["commit", "-qam", "main changes refund"]);
    let r = sb.mascc(&["prepare", "--task", "sbx/e", "--target", "main", "--json"], &sb.main);
    let p: Value = serde_json::from_str(&r.stdout).unwrap_or_else(|e| panic!("{e}: {}{}", r.stdout, r.stderr));
    assert_eq!(p["blocking"], json!([]), "{p:#}");
    assert!(p["findings"].as_array().unwrap().iter().all(|f| f["kind"] != "write_skew" && f["precision"] != "symbol"), "{p:#}");
}

/// Spec cli.md `status --warnings`: a work with no directory is found by `--task` (with `--repo`) or by
/// `MASCC_WORKSPACE` (with `MASCC_REPO`), from a directory of no repository, and its queued warnings are read.
#[test]
fn status_warnings_reads_a_work_with_no_directory() {
    let sb = sandbox();
    if kinds::skip_if_clone(&sb, "c", "the other agent works in a git worktree") {
        return;
    }
    let h = Hidden::new(&sb, "w");
    let id = attach_no_dir(&sb, &h, "sbx/w", &[])["id"].as_str().unwrap().to_string();
    let a = Host::new(&sb, &h, "sbx-w-1", &id, "sbx/w", &[]);
    a.event("start", json!({"harness": "Codex"}));
    a.write("bravo", "BRAVO");
    a.write("golf", "GOLF");
    let bob = ClaudeAgent::new(&sb, "s-bob", sb.wt("c"));
    bob.start();
    let held = |args: &[&str], env: &[(&str, &str)]| -> Vec<Value> {
        let mut all = vec!["status", "--warnings", "--json"];
        all.extend(args);
        let r = sb.mascc_with(&all, &sb.base, None, env);
        assert_eq!(r.code, 0, "{args:?}: {}{}", r.stdout, r.stderr);
        serde_json::from_str::<Value>(&r.stdout).unwrap()["warnings"].as_array().cloned().unwrap()
    };
    let lines = |ws: &[Value]| ws.iter().filter(|w| w["kind"] == "ww").map(|w| w["envelope"]["whyYou"][0]["lines"].clone()).collect::<Vec<_>>();

    bob.edit("docs/words.txt", "bravo\n", "Bravo\n");
    let got = held(&["--task", "sbx/w", "--repo", sb.main.s()], &[]);
    assert_eq!(lines(&got), [json!([2, 2])], "by --task: {got:#?}");
    assert_eq!(held(&["--task", "sbx/w", "--repo", sb.main.s()], &[]), Vec::<Value>::new(), "asking delivered them");
    bob.edit("docs/words.txt", "golf\n", "Golf\n");
    let got = held(&[], &[("MASCC_REPO", sb.main.s()), ("MASCC_WORKSPACE", &id)]);
    assert!(got.iter().any(|w| w["kind"] == "ww" && w["path"] == "docs/words.txt") && !got.iter().any(|w| w["envelope"]["whyYou"][0]["lines"] == json!([2, 2])), "by MASCC_WORKSPACE, the new one: {got:#?}");
}
