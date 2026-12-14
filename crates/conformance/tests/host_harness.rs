//! Conformance: what a host's harnesses send through the generic hook (spec/hooks.md §2, §3, §12; spec/store.md §7.4).
//! SuperTag runs Codex, Cursor and OpenCode through `mascc hook --agent generic`: OpenCode sends no `pre` at all, Codex
//! edits files by running shell commands, every attempt of a task may be a new session id, and a host names its
//! harness. A write with no pre-image still gets its changed lines (against what the work had before the call); a
//! shell write gets the same lines as Claude Code's Bash; a work's queued warnings follow it to its next session; the
//! harness's name is what status shows.

use std::fs;
use std::path::{Path, PathBuf};

use mascc_conformance::*;
use serde_json::{json, Map, Value};

const WORDS: &str = "alpha\nbravo\ncharlie\ndelta\necho\nfoxtrot\ngolf\nhotel\n";

fn sandbox() -> Sandbox {
    Sandbox::with(RepoOptions::new().files(&[("docs/words.txt", WORDS), ("README.md", "# demo\n")]).workspaces(&["c"]))
}

/// A host's checkout of main: the repository's files in a fresh git repository of its own.
fn host_checkout(sb: &Sandbox, name: &str) -> PathBuf {
    let commit = git(&sb.main, &["rev-parse", "main"]);
    let dir = sb.base.join("host").join(name);
    fs::create_dir_all(&dir).unwrap();
    for f in git(&sb.main, &["ls-tree", "-r", "--name-only", &commit]).lines() {
        let text = git(&sb.main, &["show", &format!("{commit}:{f}")]);
        sb.write_file(&dir, f, &format!("{text}\n"));
    }
    git(&dir, &["init", "-q", "-b", "work"]);
    git(&dir, &["add", "-A"]);
    git(&dir, &["-c", "user.name=host", "-c", "user.email=host@example.com", "commit", "-q", "-m", "attempt"]);
    dir
}

/// Attach `dir` to `task` (agent `builder`); the workspace's id.
fn attach(sb: &Sandbox, dir: &Path, task: &str) -> String {
    let base = git(&sb.main, &["rev-parse", "main"]);
    let r = sb.mascc(&["workspace", "attach", dir.s(), "--repo", sb.main.s(), "--base", &base, "--task", task, "--agent", "builder", "--json"], &sb.base);
    assert_eq!(r.code, 0, "attach: {}{}", r.stdout, r.stderr);
    let v: Value = serde_json::from_str(&r.stdout).unwrap();
    v["id"].as_str().unwrap().to_string()
}

/// A host's session of an attached work, sent as generic events.
struct Generic<'a> {
    sb: &'a Sandbox,
    session: String,
    cwd: PathBuf,
    env: Vec<(String, String)>,
    harness: Option<String>,
    seq: std::cell::Cell<u32>,
}

impl<'a> Generic<'a> {
    fn new(sb: &'a Sandbox, session: &str, dir: &Path, id: &str, task: &str) -> Self {
        let env = [("MASCC_REPO", sb.main.s()), ("MASCC_WORKSPACE", id), (env::TASK, task), (env::AGENT, "builder")];
        Generic { sb, session: session.into(), cwd: dir.into(), env: env.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(), harness: None, seq: Default::default() }
    }

    fn harness(mut self, h: &str) -> Self {
        self.harness = Some(h.into());
        self
    }

    fn send(&self, mut ev: Map<String, Value>) -> Value {
        ev.insert("session".into(), json!(self.session));
        ev.insert("cwd".into(), json!(self.cwd.s()));
        if let Some(h) = &self.harness {
            ev.insert("harness".into(), json!(h));
        }
        let mut env: Vec<(&str, &str)> = vec![(env::HOOK_MARKER, "1")];
        env.extend(self.env.iter().map(|(k, v)| (k.as_str(), v.as_str())));
        let r = self.sb.mascc_with(&["hook", "--agent", "generic"], &self.cwd, Some(&Value::Object(ev.clone()).to_string()), &env);
        assert_eq!((r.code, r.stderr.as_str()), (0, ""), "{ev:?}");
        serde_json::from_str(&r.stdout).unwrap_or_else(|e| panic!("not JSON ({e}): {}", r.stdout))
    }

    fn event(&self, name: &str, extra: Value) -> Value {
        let mut ev = extra.as_object().cloned().unwrap_or_default();
        ev.insert("event".into(), json!(name));
        self.send(ev)
    }

    fn next_call(&self) -> String {
        self.seq.set(self.seq.get() + 1);
        format!("{}-call-{}", self.session, self.seq.get())
    }

    /// A tool call: its pre (unless `post_only`), `run`, its post. The warnings both answers delivered.
    fn call(&self, fields: Value, post_only: bool, run: impl FnOnce()) -> Vec<Value> {
        self.call_as(fields, if post_only { Pre::None } else { Pre::Before }, run)
    }

    /// A tool call whose pre comes as `pre` says.
    fn call_as(&self, fields: Value, pre: Pre, run: impl FnOnce()) -> Vec<Value> {
        let mut ev = fields.as_object().cloned().unwrap();
        ev.insert("call".into(), json!(self.next_call()));
        let mut out = vec![];
        let mut run = Some(run);
        if pre == Pre::After {
            run.take().unwrap()();
        }
        if pre != Pre::None {
            ev.insert("event".into(), json!("pre"));
            out.extend(self.send(ev.clone())["warnings"].as_array().cloned().unwrap_or_default());
        }
        if let Some(r) = run {
            r();
        }
        ev.insert("event".into(), json!("post"));
        out.extend(self.send(ev)["warnings"].as_array().cloned().unwrap_or_default());
        out
    }
}

/// When a call's pre comes: before the tool runs, not at all (OpenCode), or after it ran (a host's notice that raced
/// the write).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Pre {
    Before,
    None,
    After,
}

/// Replace line `from` of docs/words.txt in `dir` with `to`.
fn change(dir: &Path, from: &str, to: &str) {
    let p = dir.join("docs/words.txt");
    let t = fs::read_to_string(&p).unwrap().replace(&format!("{from}\n"), &format!("{to}\n"));
    fs::write(&p, t).unwrap();
}

/// The warnings of a Claude Code call's answers (MASCC_ANSWER=full).
fn data(c: &CallResult) -> Vec<Value> {
    let mut out = vec![];
    for r in std::iter::once(&c.pre).chain(c.post.as_ref()) {
        if let Ok(a) = serde_json::from_str::<Value>(&r.stdout) {
            out.extend(a["mascc"]["warnings"].as_array().cloned().unwrap_or_default());
        }
    }
    out
}

/// `mascc findings --all --attached --json`: each work's (task, warnings, gone).
/// One work of the feed: its task, warnings and gone.
type FeedWork = (String, Vec<Value>, Vec<Value>);

fn feed(sb: &Sandbox, since: Option<&str>) -> (Vec<FeedWork>, String) {
    let mut args = vec!["findings", "--all", "--attached", "--json", "--repo", sb.main.s()];
    if let Some(s) = since {
        args.extend(["--since", s]);
    }
    let v = sb.json(&args, &sb.base);
    let works = v["works"].as_array().unwrap().iter().map(|w| (w["task"].as_str().unwrap().to_string(), w["warnings"].as_array().unwrap().clone(), w["gone"].as_array().cloned().unwrap_or_default())).collect();
    (works, v["cursor"].as_str().map(str::to_string).unwrap_or_else(|| v["cursor"].to_string()))
}

/// The conflicts a work was told (its hooks' answers and its feed): (id, kind).
fn conflicts(told: &[Value], fed: &[FeedWork], task: &str) -> Vec<(String, String, Value)> {
    let mut all: Vec<Value> = told.to_vec();
    all.extend(fed.iter().filter(|(t, _, _)| t == task).flat_map(|(_, w, _)| w.clone()));
    let mut out: Vec<(String, String, Value)> = vec![];
    for w in all.iter().filter(|w| w["severity"] == "conflict") {
        let id = w["id"].as_str().unwrap().to_string();
        if !out.iter().any(|(i, _, _)| *i == id) {
            out.push((id, w["kind"].as_str().unwrap().to_string(), w["lines"].clone()));
        }
    }
    out
}

fn line_writes(sb: &Sandbox, ws: &str) -> Vec<Value> {
    sb.sql(
        "SELECT r.path, a.line_start, a.line_end, a.old_start, a.old_end, a.version_before IS NOT NULL AS before FROM access a JOIN resource r ON r.id = a.resource_id
          WHERE a.workspace_id = ? AND a.mode = 'write' ORDER BY a.id",
        &[json!(ws)],
    )
}

/// Spec hooks.md §2 "A write with no pre-image": two attached works both change line 2, each write sent as a generic
/// `post` alone (OpenCode sends no `pre`). Each write is recorded at line 2, against the work's last known state of the
/// file, and each side is told one line-level `ww` at host severity `conflict`.
#[test]
fn post_only_writes_of_the_same_line_are_a_line_level_conflict_on_both_sides() {
    let sb = sandbox();
    let (da, db) = (host_checkout(&sb, "a"), host_checkout(&sb, "b"));
    let (ia, ib) = (attach(&sb, &da, "builder/a"), attach(&sb, &db, "builder/b"));
    let a = Generic::new(&sb, "oc-a", &da, &ia, "builder/a").harness("OpenCode");
    let b = Generic::new(&sb, "oc-b", &db, &ib, "builder/b").harness("OpenCode");
    a.event("start", json!({}));
    b.event("start", json!({}));
    let mut told_a = a.call(json!({"tool": "write", "name": "edit", "paths": ["docs/words.txt"]}), true, || change(&da, "bravo", "BRAVO"));
    let mut told_b = b.call(json!({"tool": "write", "name": "edit", "paths": ["docs/words.txt"]}), true, || change(&db, "bravo", "Bravo"));
    for ws in [&ia, &ib] {
        let w = line_writes(&sb, ws);
        assert_eq!(w.len(), 1, "{w:#?}");
        assert_eq!((w[0]["line_start"].as_i64(), w[0]["line_end"].as_i64(), w[0]["old_start"].as_i64(), w[0]["old_end"].as_i64(), w[0]["before"].as_i64()), (Some(2), Some(2), Some(2), Some(2), Some(1)), "{w:#?}");
    }
    // Each is told at its next event (a's conflict was queued at b's write).
    told_a.extend(a.event("prompt", json!({}))["warnings"].as_array().cloned().unwrap_or_default());
    told_b.extend(b.event("prompt", json!({}))["warnings"].as_array().cloned().unwrap_or_default());
    let (fed, _) = feed(&sb, None);
    for (task, told) in [("builder/a", &told_a), ("builder/b", &told_b)] {
        let c = conflicts(told, &fed, task);
        assert_eq!(c.len(), 1, "{task}: exactly one conflict: {c:#?}\n{told:#?}");
        assert_eq!((c[0].1.as_str(), &c[0].2), ("ww", &json!([2, 2])), "{task}: the same line: {c:#?}");
    }
    // A later post-only write of another line is diffed against the state after the first: line 7 alone.
    a.call(json!({"tool": "write", "paths": ["docs/words.txt"]}), true, || change(&da, "golf", "GOLF"));
    let w = line_writes(&sb, &ia);
    assert_eq!((w.len(), w[1]["line_start"].as_i64(), w[1]["line_end"].as_i64(), w[1]["old_start"].as_i64()), (2, Some(7), Some(7), Some(7)), "{w:#?}");
}

/// Spec hooks.md §2: a shell command that edits a file (Codex's `python3 -c`, sent as a generic `exec` with no paths)
/// records the lines it changed as that call's writes, with its pre and post, and with its post alone; against a Claude
/// Code `Edit` of the same line, each side gets exactly one same-lines conflict.
#[test]
fn a_shell_write_through_the_generic_hook_is_a_same_lines_conflict_with_a_claude_code_edit() {
    for pre in [Pre::Before, Pre::None, Pre::After] {
        let sb = sandbox();
        let (da, db) = (host_checkout(&sb, "cc"), host_checkout(&sb, "codex"));
        let (ia, ib) = (attach(&sb, &da, "builder/cc"), attach(&sb, &db, "builder/codex"));
        let cc = ClaudeAgent::new(&sb, "cc", &da).env("MASCC_REPO", sb.main.s()).env("MASCC_WORKSPACE", &ia).env(env::TASK, "builder/cc").env(env::AGENT, "builder").env("MASCC_ANSWER", "full");
        let cx = Generic::new(&sb, "codex-1", &db, &ib, "builder/codex").harness("Codex");
        cc.start();
        cx.event("start", json!({}));
        let mut told_cc = data(&cc.edit("docs/words.txt", "bravo\n", "BRAVO\n"));
        let mut told_cx = cx.call(json!({"tool": "exec", "name": "shell", "command": "cat docs/words.txt"}), false, || {});
        let py = "python3 -c \"import pathlib; p = pathlib.Path('docs/words.txt'); p.write_text(p.read_text().replace('bravo', 'Bravo'))\"";
        told_cx.extend(cx.call_as(json!({"tool": "exec", "name": "shell", "command": py}), pre, || change(&db, "bravo", "Bravo")));
        let w = line_writes(&sb, &ib);
        assert_eq!(w.len(), 1, "{pre:?}: the shell write's lines: {w:#?}");
        assert_eq!((w[0]["line_start"].as_i64(), w[0]["line_end"].as_i64()), (Some(2), Some(2)), "{pre:?}: {w:#?}");
        told_cc.extend(data(&cc.read("README.md")));
        told_cx.extend(cx.event("prompt", json!({}))["warnings"].as_array().cloned().unwrap_or_default());
        let (fed, _) = feed(&sb, None);
        for (task, told) in [("builder/cc", &told_cc), ("builder/codex", &told_cx)] {
            let c = conflicts(told, &fed, task);
            assert_eq!(c.len(), 1, "{pre:?}, {task}: exactly one conflict: {c:#?}\n{told:#?}");
            assert_eq!(c[0].1, "ww", "{pre:?}, {task}: {c:#?}");
        }
    }
}

/// Spec hooks.md §12: a host's tool mascc knows nothing of (OpenCode's `apply_patch`, sent as a generic `other` with no
/// paths) is checked for writes after the fact, as an `exec` it can't follow is: the lines it changed are its writes,
/// with its pre and with its post alone, and against a Claude Code `Write` of the same line in another attached work,
/// each side gets exactly one same-lines conflict. A read-only `other` (a web fetch) records no write.
#[test]
fn an_unmapped_edit_tool_sent_as_other_is_a_same_lines_conflict_with_a_claude_code_write() {
    for pre in [Pre::Before, Pre::None, Pre::After] {
        let sb = sandbox();
        let (da, db) = (host_checkout(&sb, "cc"), host_checkout(&sb, "oc"));
        let (ia, ib) = (attach(&sb, &da, "builder/cc"), attach(&sb, &db, "builder/oc"));
        let cc = ClaudeAgent::new(&sb, "cc", &da).env("MASCC_REPO", sb.main.s()).env("MASCC_WORKSPACE", &ia).env(env::TASK, "builder/cc").env(env::AGENT, "builder").env("MASCC_ANSWER", "full");
        let oc = Generic::new(&sb, "oc-1", &db, &ib, "builder/oc").harness("OpenCode");
        cc.start();
        oc.event("start", json!({}));
        let mut told_cc = data(&cc.write("docs/words.txt", &WORDS.replace("bravo\n", "BRAVO\n")));
        let mut told_oc = oc.call_as(json!({"tool": "other", "name": "webfetch"}), pre, || {});
        assert_eq!(line_writes(&sb, &ib), Vec::<Value>::new(), "{pre:?}: a web fetch writes nothing");
        told_oc.extend(oc.call_as(json!({"tool": "other", "name": "apply_patch"}), pre, || change(&db, "bravo", "Bravo")));
        let w = line_writes(&sb, &ib);
        assert_eq!(w.len(), 1, "{pre:?}: the patch's lines: {w:#?}");
        assert_eq!((w[0]["path"].as_str(), w[0]["line_start"].as_i64(), w[0]["line_end"].as_i64(), w[0]["old_start"].as_i64()), (Some("docs/words.txt"), Some(2), Some(2), Some(2)), "{pre:?}: {w:#?}");
        let tools = sb.sql("SELECT c.tool_name FROM call c JOIN txn t ON t.id = c.txn_id WHERE t.workspace_id = ? ORDER BY c.id", &[json!(ib)]);
        assert_eq!(tools.iter().map(|t| t["tool_name"].as_str().unwrap()).collect::<Vec<_>>(), ["webfetch", "apply_patch"], "{pre:?}: the host's names");
        oc.event("batch", json!({}));
        told_cc.extend(data(&cc.read("README.md")));
        told_oc.extend(oc.event("prompt", json!({}))["warnings"].as_array().cloned().unwrap_or_default());
        let (fed, _) = feed(&sb, None);
        for (task, told) in [("builder/cc", &told_cc), ("builder/oc", &told_oc)] {
            let c = conflicts(told, &fed, task);
            assert_eq!(c.len(), 1, "{pre:?}, {task}: exactly one conflict: {c:#?}\n{told:#?}");
            assert_eq!((c[0].1.as_str(), &c[0].2), ("ww", &json!([2, 2])), "{pre:?}, {task}: the same line: {c:#?}");
        }
    }
}

/// The milliseconds of each call's post, and of its post and batch.
type Times = (Vec<u128>, Vec<u128>);

/// The cost of checking an `other` after the fact (spec/hooks.md §4, §12): in an attached work, 60 `other` calls (pre,
/// post, batch) that change nothing and 60 that change one line, interleaved with the same `exec` calls so both see the
/// same load. Budget: an `other`'s post under 150 ms at p95. A busy machine fails it without a regression: run on a
/// quiet one (`cargo test --release -p mascc-conformance --test host_harness -- --ignored --nocapture`).
#[test]
#[ignore = "measures speed: run on a quiet machine"]
fn an_other_call_checked_after_the_fact_stays_in_the_hook_budget() {
    let sb = sandbox();
    let d = host_checkout(&sb, "a");
    let id = attach(&sb, &d, "builder/a");
    let a = Generic::new(&sb, "oc-a", &d, &id, "builder/a").harness("OpenCode");
    a.event("start", json!({}));
    let kinds = [("other", json!({"tool": "other", "name": "apply_patch"})), ("exec", json!({"tool": "exec", "name": "shell", "command": "python3 x.py"}))];
    let mut times: std::collections::BTreeMap<(&str, bool), Times> = Default::default();
    for i in 0..60 {
        for change in [false, true] {
            for (label, fields) in &kinds {
                let mut ev = fields.as_object().cloned().unwrap();
                let call = a.next_call();
                ev.insert("call".into(), json!(call));
                ev.insert("event".into(), json!("pre"));
                a.send(ev.clone());
                if change {
                    let f = d.join("docs/words.txt");
                    let mut lines: Vec<String> = fs::read_to_string(&f).unwrap().lines().map(str::to_string).collect();
                    lines[i % 8] = format!("{label}-{i}");
                    fs::write(&f, lines.join("\n") + "\n").unwrap();
                }
                ev.insert("event".into(), json!("post"));
                let t = std::time::Instant::now();
                a.send(ev);
                let post = t.elapsed().as_millis();
                a.event("batch", json!({"calls": [call]}));
                let e = times.entry((label, change)).or_default();
                e.0.push(post);
                e.1.push(t.elapsed().as_millis());
            }
        }
    }
    let p = |v: &[u128], q: usize| {
        let mut v = v.to_vec();
        v.sort_unstable();
        v[(v.len() * q / 100).min(v.len() - 1)]
    };
    let mut report = String::new();
    for ((label, change), (post, both)) in &times {
        let what = if *change { "one change" } else { "no change" };
        report.push_str(&format!("{label}, {what}: post p50 {} p95 {} ms; post+batch p50 {} p95 {} max {} ms\n", p(post, 50), p(post, 95), p(both, 50), p(both, 95), p(both, 100)));
    }
    eprintln!("{report}");
    for change in [false, true] {
        assert!(p(&times[&("other", change)].0, 95) < 150, "{report}");
    }
}

/// A generic `write` whose pre came after the write (Codex's pre is a notice that can race it) and Codex's `apply_patch`
/// sent as an `exec` with no pre: both record the lines they changed, as a pre before the write would.
#[test]
fn a_raced_pre_and_an_apply_patch_command_record_their_changed_lines() {
    let sb = sandbox();
    let da = host_checkout(&sb, "a");
    let ia = attach(&sb, &da, "builder/a");
    let a = Generic::new(&sb, "codex-a", &da, &ia, "builder/a").harness("Codex");
    a.event("start", json!({}));
    a.call_as(json!({"tool": "write", "paths": ["docs/words.txt"]}), Pre::After, || change(&da, "bravo", "BRAVO"));
    let patch = "apply_patch <<'EOF'\n*** Begin Patch\n*** Update File: docs/words.txt\n@@\n-golf\n+GOLF\n*** End Patch\nEOF";
    a.call_as(json!({"tool": "exec", "name": "shell", "command": patch}), Pre::None, || change(&da, "golf", "GOLF"));
    let w = line_writes(&sb, &ia);
    let lines: Vec<(Option<i64>, Option<i64>)> = w.iter().map(|x| (x["line_start"].as_i64(), x["old_start"].as_i64())).collect();
    assert_eq!(lines, [(Some(2), Some(2)), (Some(7), Some(7))], "{w:#?}");
    let tools = sb.sql("SELECT tool_name FROM call ORDER BY id", &[]);
    assert_eq!(tools.iter().map(|t| t["tool_name"].as_str().unwrap()).collect::<Vec<_>>(), ["Write", "apply_patch"]);
}

/// Spec hooks.md "The feed and the hook", store.md §7.4 "Attempts": a warning queued for the session of an attempt is
/// delivered once to the work's next session (a re-attach with a new session id), at its first prompt, and the feed's
/// `gone` lists it as delivered. The re-attach ends the earlier session.
#[test]
fn a_work_s_queued_warning_follows_it_to_the_next_attempt_s_session() {
    let sb = sandbox();
    let (da, db) = (host_checkout(&sb, "a1"), host_checkout(&sb, "b"));
    let (ia, ib) = (attach(&sb, &da, "builder/a"), attach(&sb, &db, "builder/b"));
    let s1 = Generic::new(&sb, "a-attempt-1", &da, &ia, "builder/a").harness("Cursor");
    let b = Generic::new(&sb, "b-1", &db, &ib, "builder/b").harness("Cursor");
    s1.event("start", json!({}));
    b.event("start", json!({}));
    s1.call(json!({"tool": "write", "paths": ["docs/words.txt"]}), false, || change(&da, "bravo", "BRAVO"));
    b.call(json!({"tool": "write", "paths": ["docs/words.txt"]}), false, || change(&db, "bravo", "Bravo"));
    // s1's conflict is queued for it; the feed lists it.
    let (fed, cursor) = feed(&sb, None);
    let queued: Vec<Value> = fed.iter().filter(|(t, _, _)| t == "builder/a").flat_map(|(_, w, _)| w.clone()).filter(|w| w["severity"] == "conflict").collect();
    assert_eq!(queued.len(), 1, "{fed:#?}");
    let id = queued[0]["id"].as_str().unwrap().to_string();

    // The next attempt: a new directory, the same task, a new session id.
    let da2 = host_checkout(&sb, "a2");
    fs::write(da2.join("docs/words.txt"), fs::read_to_string(da.join("docs/words.txt")).unwrap()).unwrap();
    assert_eq!(attach(&sb, &da2, "builder/a"), ia);
    let ended = sb.sql("SELECT ended_at IS NOT NULL AS ended, end_reason FROM session WHERE id = 'a-attempt-1'", &[]);
    assert_eq!((ended[0]["ended"].as_i64(), ended[0]["end_reason"].as_str()), (Some(1), Some("reattached")), "{ended:?}");
    let s2 = Generic::new(&sb, "a-attempt-2", &da2, &ia, "builder/a").harness("Cursor");
    let got = s2.event("prompt", json!({}));
    let ids: Vec<&str> = got["warnings"].as_array().unwrap().iter().filter_map(|w| w["id"].as_str()).collect();
    assert_eq!(ids, [id.as_str()], "delivered to the next session at its first prompt: {got:#}");
    let again = s2.call(json!({"tool": "read", "paths": ["README.md"]}), false, || {});
    assert!(!again.iter().any(|w| w["id"] == json!(id)), "once: {again:#?}");
    let (fed, _) = feed(&sb, Some(&cursor));
    let gone: Vec<Value> = fed.iter().filter(|(t, _, _)| t == "builder/a").flat_map(|(_, _, g)| g.clone()).collect();
    assert!(gone.contains(&json!({"id": id, "why": "delivered"})), "{fed:#?}");
    assert!(!fed.iter().filter(|(t, _, _)| t == "builder/a").any(|(_, w, _)| w.iter().any(|x| x["id"] == json!(id))), "no longer queued: {fed:#?}");
}

/// Under an attachment, a new harness session id for the same work (Claude Code's transcript restarted, no re-attach)
/// takes over the work's queue: the warning queued for S1 is delivered once to S2. A host that sends one session id
/// across re-attaches keeps its session: its events after the re-attach are recorded and delivered as before.
#[test]
fn a_new_session_of_an_attached_work_takes_over_its_queue_and_a_reused_session_id_survives_a_reattach() {
    let sb = sandbox();
    let (da, db) = (host_checkout(&sb, "a"), host_checkout(&sb, "b"));
    let (ia, ib) = (attach(&sb, &da, "builder/a"), attach(&sb, &db, "builder/b"));
    let cc = |s: &str| ClaudeAgent::new(&sb, s, &da).env("MASCC_REPO", sb.main.s()).env("MASCC_WORKSPACE", &ia).env(env::TASK, "builder/a").env(env::AGENT, "builder").env("MASCC_ANSWER", "full");
    let s1 = cc("cc-s1");
    let b = Generic::new(&sb, "builder/b", &db, &ib, "builder/b").harness("Codex");
    s1.start();
    b.event("start", json!({}));
    s1.edit("docs/words.txt", "bravo\n", "BRAVO\n");
    b.call(json!({"tool": "write", "paths": ["docs/words.txt"]}), false, || change(&db, "bravo", "Bravo"));
    let pending = sb.sql("SELECT recipient_session FROM notification WHERE delivered_at IS NULL AND kind = 'ww' AND recipient_session LIKE 'cc-%'", &[]);
    assert_eq!(pending.len(), 1, "queued for S1: {pending:?}");
    // S2: the same work, a new session id, its first event a prompt.
    let s2 = cc("cc-s2");
    let got = s2.event("UserPromptSubmit", json!({"prompt": "go on"}));
    let ws: Vec<Value> = serde_json::from_str::<Value>(&got.stdout).ok().and_then(|a| a["mascc"]["warnings"].as_array().cloned()).unwrap_or_default();
    assert_eq!(ws.iter().filter(|w| w["kind"] == "ww").count(), 1, "delivered to S2: {}", got.stdout);
    assert!(data(&s2.read("README.md")).iter().all(|w| w["kind"] != "ww"), "once");
    assert!(data(&s1.read("README.md")).iter().all(|w| w["kind"] != "ww"), "not again to S1");

    // b's host sends one session id (its task key) across attempts: a re-attach does not lose its next events.
    let db2 = host_checkout(&sb, "b2");
    fs::write(db2.join("docs/words.txt"), fs::read_to_string(db.join("docs/words.txt")).unwrap()).unwrap();
    attach(&sb, &db2, "builder/b");
    let b2 = Generic::new(&sb, "builder/b", &db2, &ib, "builder/b").harness("Codex");
    s1.edit("docs/words.txt", "golf\n", "GOLF\n");
    b2.call(json!({"tool": "write", "paths": ["docs/words.txt"]}), false, || change(&db2, "golf", "Golf"));
    let row = sb.sql("SELECT ended_at IS NULL AS live FROM session WHERE id = 'builder%2Fb'", &[]);
    assert_eq!(row.first().and_then(|r| r["live"].as_i64()), Some(1), "the reused session is live again: {row:?}");
    let n = sb.sql("SELECT COUNT(*) AS n FROM notification WHERE recipient_session = 'builder%2Fb' AND kind = 'ww'", &[]);
    assert!(n[0]["n"].as_i64().unwrap() >= 2, "warnings still reach it: {n:?}");
}

/// Spec hooks.md §12: a generic session id is one top-level session even with slashes in it (the generic shape has no
/// subagents), and a session is never told about itself in its checkout.
#[test]
fn a_generic_session_id_with_slashes_is_one_top_level_session() {
    let sb = sandbox();
    let da = host_checkout(&sb, "a");
    let ia = attach(&sb, &da, "builder/work/1");
    let s = Generic::new(&sb, "builder/work/1", &da, &ia, "builder/work/1");
    s.event("start", json!({}));
    let mut told = s.call(json!({"tool": "read", "paths": ["docs/words.txt"]}), false, || {});
    told.extend(s.call(json!({"tool": "write", "paths": ["docs/words.txt"]}), false, || change(&da, "bravo", "BRAVO")));
    let sessions = sb.sql("SELECT id, parent_id FROM session", &[]);
    assert_eq!(sessions.len(), 1, "{sessions:?}");
    assert!(sessions[0]["parent_id"].is_null(), "{sessions:?}");
    let all = sb.sql("SELECT kind, message FROM notification", &[]);
    assert!(all.is_empty(), "nothing about itself: {all:?}\n{told:?}");
}

/// Spec hooks.md §12 `harness`: status names a generic session by its host's harness.
#[test]
fn a_generic_session_s_harness_is_what_status_shows() {
    let sb = sandbox();
    let da = host_checkout(&sb, "a");
    let ia = attach(&sb, &da, "builder/a");
    let s = Generic::new(&sb, "cursor-1", &da, &ia, "builder/a").harness("Cursor");
    s.event("start", json!({}));
    s.call(json!({"tool": "read", "paths": ["docs/words.txt"]}), false, || {});
    assert_eq!(sb.sql("SELECT agent_kind, harness FROM session", &[])[0], json!({"agent_kind": "generic", "harness": "Cursor"}));
    let st = sb.mascc(&["status"], &sb.main);
    assert!(st.stdout.contains("(Cursor,"), "{}", st.stdout);
    assert!(!st.stdout.contains("generic"), "{}", st.stdout);
    // Bad harness values are the host's bug.
    for bad in [json!(""), json!("x".repeat(41)), json!("tab\there"), json!(7)] {
        let ev = json!({"event": "prompt", "session": "x", "harness": bad});
        let r = sb.mascc_with(&["hook", "--agent", "generic"], &da, Some(&ev.to_string()), &[(env::HOOK_MARKER, "1")]);
        assert_eq!(r.code, 2, "{bad}: {r:?}");
        assert!(r.stderr.contains("`harness`"), "{}", r.stderr);
    }
}
