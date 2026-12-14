//! Conformance: warnings claim only what is true, in words an agent can repeat to a person (spec/hooks.md "Warning
//! delivery", "Text for an agent"). SuperTag's live case: two attached works of one agent (`builder`), the same file,
//! both uncommitted, each edited through Bash.

use std::fs;
use std::path::{Path, PathBuf};

use mascc_conformance::*;
use serde_json::Value;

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

/// Attach `dir` to `task` with `extra` labels; the workspace's id.
fn attach(sb: &Sandbox, dir: &Path, task: &str, extra: &[&str]) -> String {
    let base = git(&sb.main, &["rev-parse", "main"]);
    let mut args = vec!["workspace", "attach", dir.s(), "--repo", sb.main.s(), "--base", &base, "--task", task, "--json"];
    args.extend_from_slice(extra);
    let r = sb.mascc(&args, &sb.base);
    assert_eq!(r.code, 0, "attach: {}{}", r.stdout, r.stderr);
    let v: Value = serde_json::from_str(&r.stdout).unwrap();
    v["id"].as_str().unwrap().to_string()
}

/// The work's agent session in its attached directory, as SuperTag runs it (`MASCC_ANSWER=full`: the data too).
fn session<'a>(sb: &'a Sandbox, s: &str, dir: &Path, id: &str, task: &str, agent: &str) -> ClaudeAgent<'a> {
    ClaudeAgent::new(sb, s, dir).env("MASCC_REPO", sb.main.s()).env("MASCC_WORKSPACE", id).env(env::AGENT, agent).env(env::TASK, task).env("MASCC_ANSWER", "full")
}

/// A session of an attached work whose agent comes only from its attach (`--agent`): no `MASCC_AGENT`.
fn session_without_label<'a>(sb: &'a Sandbox, s: &str, dir: &Path, id: &str, task: &str) -> ClaudeAgent<'a> {
    ClaudeAgent::new(sb, s, dir).env("MASCC_REPO", sb.main.s()).env("MASCC_WORKSPACE", id).env(env::TASK, task).env("MASCC_ANSWER", "full")
}

/// Change one line of docs/words.txt through Bash (sed), as the live sessions did.
fn sed(a: &ClaudeAgent, dir: &Path, from: &str, to: &str) -> CallResult {
    let p = dir.join("docs/words.txt");
    a.bash(&format!("sed -i '' 's/^{from}$/{to}/' docs/words.txt"), || {
        let t = fs::read_to_string(&p).unwrap().replace(&format!("{from}\n"), &format!("{to}\n"));
        fs::write(&p, t).unwrap();
        String::new()
    })
}

/// The warnings of a call's answers, as data.
fn data(c: &CallResult) -> Vec<Value> {
    let mut out = vec![];
    for r in std::iter::once(&c.pre).chain(c.post.as_ref()) {
        if let Ok(a) = serde_json::from_str::<Value>(&r.stdout) {
            out.extend(a["mascc"]["warnings"].as_array().cloned().unwrap_or_default());
        }
    }
    out
}

/// The ww warning of a call, as text and as data.
fn ww(c: &CallResult) -> (String, Value) {
    let d = data(c);
    let w = d.iter().find(|w| w["kind"] == "ww").cloned().unwrap_or_else(|| panic!("a ww warning: {d:#?}\n{}", c.context));
    (c.context.clone(), w)
}

/// Text an agent repeats to people: no bracketed severity or finding id, no `L4`, no task key, no stale claim.
fn says_only_what_is_true(told: &str, key: &str) {
    for code in ["[low]", "[medium]", "[high]", "[ww]", "[stale_read]"] {
        assert!(!told.contains(code), "no {code}: {told}");
    }
    assert!(!regex::Regex::new(r"\bL\d").unwrap().is_match(told), "lines in words: {told}");
    assert!(!told.contains(key), "no task key: {told}");
    assert!(!told.contains("stale") && !told.contains("can't block your landing"), "nothing it built on changed: {told}");
}

#[test]
fn two_sessions_of_one_agent_on_other_lines_of_one_file_both_uncommitted() {
    let sb = sandbox();
    let (da, db) = (host_checkout(&sb, "live-a"), host_checkout(&sb, "live-b"));
    let ia = attach(&sb, &da, "builder/live-a", &["--agent", "builder", "--for", "local"]);
    let ib = attach(&sb, &db, "builder/live-b", &["--agent", "builder", "--for", "local"]);
    let a = session(&sb, "live-a", &da, &ia, "builder/live-a", "builder");
    let b = session(&sb, "live-b", &db, &ib, "builder/live-b", "builder");
    a.start();
    b.start();
    sed(&a, &da, "foxtrot", "FOXTROT");
    let (told, w) = ww(&sed(&b, &db, "charlie", "CHARLIE"));
    assert!(told.contains("\n- docs/words.txt: another session of yours is also changing other lines of this file (line 6), not committed yet."), "{told}");
    assert!(told.contains("For you: Your change to docs/words.txt line 3 and theirs will be combined when both land; check they fit together."), "{told}");
    says_only_what_is_true(&told, "builder/live-a");
    assert!(!told.contains("for local") && !told.contains("builder"), "{told}");
    // The host's data keeps what the text leaves out: the key, mascc's own severity, the finding id.
    assert_eq!((w["severity"].as_str(), w["rank"].as_str(), w["kind"].as_str()), (Some("awareness"), Some("low"), Some("ww")), "{w:#}");
    assert_eq!((w["other"]["task"].as_str(), w["other"]["agent"].as_str(), w["other"]["for"].as_str()), (Some("builder/live-a"), Some("builder"), Some("local")), "{w:#}");
    says_only_what_is_true(w["text"].as_str().unwrap(), "builder/live-a");
}

#[test]
fn two_sessions_of_one_agent_on_the_same_line_keep_the_advice_and_a_title_names_the_other() {
    let sb = sandbox();
    let (da, db) = (host_checkout(&sb, "live-a"), host_checkout(&sb, "live-b"));
    let ia = attach(&sb, &da, "builder/live-a", &["--agent", "builder", "--for", "local", "--title", "Shout bravo"]);
    let ib = attach(&sb, &db, "builder/live-b", &["--agent", "builder", "--for", "local"]);
    let a = session(&sb, "live-a", &da, &ia, "builder/live-a", "builder");
    let b = session(&sb, "live-b", &db, &ib, "builder/live-b", "builder");
    a.start();
    b.start();
    sed(&a, &da, "bravo", "BRAVO");
    let (told, w) = ww(&sed(&b, &db, "bravo", "Bravo"));
    assert!(told.contains("- docs/words.txt: your own other work, \"Shout bravo\" is also changing line 2 (you changed line 2), not committed yet. Whoever integrates second will have to resolve a conflict there; keep your change minimal, or coordinate."), "{told}");
    // The same line changed by both: they do not simply combine (spec/findings.md "What a warning carries", `order`).
    assert!(told.contains("For you: Your change to docs/words.txt line 2 and theirs overlap: they conflict when the second of you lands."), "{told}");
    assert!(!told.contains("will be combined"), "{told}");
    says_only_what_is_true(&told, "builder/live-a");
    assert_eq!((w["severity"].as_str(), w["rank"].as_str()), (Some("conflict"), Some("high")), "{w:#}");
}

#[test]
fn an_attached_work_s_agent_from_its_attach_alone_is_the_readers_own() {
    let sb = sandbox();
    let (da, db) = (host_checkout(&sb, "live-a"), host_checkout(&sb, "live-b"));
    let ia = attach(&sb, &da, "builder/live-a", &["--agent", "builder"]);
    let ib = attach(&sb, &db, "builder/live-b", &["--agent", "builder"]);
    let a = session_without_label(&sb, "live-a", &da, &ia, "builder/live-a");
    let b = session_without_label(&sb, "live-b", &db, &ib, "builder/live-b");
    a.start();
    b.start();
    sed(&a, &da, "foxtrot", "FOXTROT");
    let (told, _) = ww(&sed(&b, &db, "charlie", "CHARLIE"));
    assert!(told.contains("- docs/words.txt: another session of yours is also changing"), "{told}");
    says_only_what_is_true(&told, "builder/live-a");
}

#[test]
fn another_agent_for_the_same_requester_is_named_without_it() {
    let sb = sandbox();
    let (da, db, dc) = (host_checkout(&sb, "live-a"), host_checkout(&sb, "live-b"), host_checkout(&sb, "live-c"));
    let ia = attach(&sb, &da, "carol/1", &["--agent", "carol", "--for", "local"]);
    let ib = attach(&sb, &db, "builder/live-b", &["--agent", "builder", "--for", "local"]);
    let ic = attach(&sb, &dc, "dave/1", &["--agent", "dave", "--for", "Bob"]);
    let a = session(&sb, "carol", &da, &ia, "carol/1", "carol");
    let b = session(&sb, "live-b", &db, &ib, "builder/live-b", "builder");
    let c = session(&sb, "dave", &dc, &ic, "dave/1", "dave");
    for x in [&a, &b, &c] {
        x.start();
    }
    sed(&a, &da, "foxtrot", "FOXTROT");
    sed(&c, &dc, "hotel", "HOTEL");
    let told = sed(&b, &db, "charlie", "CHARLIE").context;
    assert!(told.contains("- docs/words.txt: carol is also changing other lines of this file (line 6) in their uncommitted work."), "{told}");
    assert!(told.contains("dave (for Bob)"), "another requester is said: {told}");
    says_only_what_is_true(&told, "carol/1");
}

#[test]
fn a_harness_s_agent_keeps_the_block_format_and_is_not_told_its_work_is_stale() {
    let sb = sandbox();
    let alice = ClaudeAgent::new(&sb, "alice", sb.main.clone()).env(env::AGENT, "alice");
    let carol = ClaudeAgent::new(&sb, "carol", sb.wt("c")).env(env::AGENT, "carol");
    alice.start();
    carol.start();
    sed(&carol, &sb.wt("c"), "foxtrot", "FOXTROT");
    let told = sed(&alice, &sb.main, "charlie", "CHARLIE").context;
    assert!(told.contains("- [low] docs/words.txt: carol (workspace wt-c, branch c) is also changing other lines of this file (L6) in their uncommitted work."), "{told}");
    assert!(told.contains("[ww]") && told.contains("For you: Your change to docs/words.txt line 3 and theirs will be combined when both land; check they fit together."), "{told}");
    assert!(!told.contains("stale"), "{told}");
}

/// `mascc findings --all --attached --json`, from outside the repository: each work's warnings.
fn feed(sb: &Sandbox) -> Vec<(String, Vec<Value>)> {
    let v = sb.json(&["findings", "--all", "--attached", "--json", "--repo", sb.main.s()], &sb.base);
    v["works"].as_array().unwrap().iter().map(|w| (w["task"].as_str().unwrap().to_string(), w["warnings"].as_array().unwrap().clone())).collect()
}

/// Text an attached work's agent reads: no command (its host runs mascc and git) and no mascc jargon.
fn no_command_or_jargon(told: &str) {
    for word in ["`mascc ", "`git ", "mascc diff", "snapshot", "@@ "] {
        assert!(!told.contains(word), "no {word:?}: {told}");
    }
}

/// SuperTag's step-3 case: two sessions of one agent (the same first-prompt-line title), separate checkouts, both
/// change line 2 through Bash, both uncommitted. Each side has exactly one conflict (the ww); a read of the line the
/// other changed but has not landed is awareness. The feed's text is what the hook gives the agent: no command, no
/// "snapshot", and the other session is "another session of yours", not the title both share.
#[test]
fn two_sessions_on_the_same_line_both_uncommitted_have_one_conflict_each_and_plain_text() {
    let sb = sandbox();
    let (da, db) = (host_checkout(&sb, "live-a"), host_checkout(&sb, "live-b"));
    let title = ["--agent", "builder", "--for", "local", "--title", "Fix the words"];
    let ia = attach(&sb, &da, "builder/live-a", &title);
    let ib = attach(&sb, &db, "builder/live-b", &title);
    let a = session(&sb, "live-a", &da, &ia, "builder/live-a", "builder");
    let b = session(&sb, "live-b", &db, &ib, "builder/live-b", "builder");
    a.start();
    b.start();
    // Each reads the file (its lines), then changes line 2.
    let cat = |x: &ClaudeAgent, d: &Path| x.bash("cat docs/words.txt", || fs::read_to_string(d.join("docs/words.txt")).unwrap());
    let mut told: Vec<(&str, CallResult)> = vec![("builder/live-a", a.read("docs/words.txt")), ("builder/live-b", b.read("docs/words.txt"))];
    told.push(("builder/live-a", sed(&a, &da, "bravo", "BRAVO")));
    told.push(("builder/live-b", sed(&b, &db, "bravo", "Bravo")));

    // The feed (what is queued: b heard its ww at its own write) and what the hooks delivered: one conflict id per
    // side, the ww; anything else between them is awareness.
    let works = feed(&sb);
    for task in ["builder/live-a", "builder/live-b"] {
        let mut ws: Vec<Value> = told.iter().filter(|(t, _)| *t == task).flat_map(|(_, c)| data(c)).collect();
        ws.extend(works.iter().filter(|(t, _)| t == task).flat_map(|(_, w)| w.clone()));
        let conflicts: std::collections::BTreeSet<(String, String)> =
            ws.iter().filter(|w| w["severity"] == "conflict").map(|w| (w["id"].as_str().unwrap().to_string(), w["kind"].as_str().unwrap().to_string())).collect();
        assert_eq!(conflicts.len(), 1, "{task}: one conflict: {ws:#?}");
        assert_eq!(conflicts.first().unwrap().1, "ww", "{task}: {ws:#?}");
        for w in ws.iter().filter(|w| w["kind"] == "stale_read") {
            assert_eq!(w["severity"], "awareness", "{task}: a read of what the other has not landed: {w:#}");
        }
    }
    for (task, ws) in &works {
        for w in ws {
            let t = w["text"].as_str().unwrap();
            no_command_or_jargon(t);
            says_only_what_is_true(t, if task == "builder/live-a" { "builder/live-b" } else { "builder/live-a" });
            assert!(!t.contains("Fix the words"), "the title both share names neither: {t}");
        }
    }
    let ww_a = works.iter().find(|(t, _)| t == "builder/live-a").unwrap().1.iter().find(|w| w["kind"] == "ww").unwrap();
    assert!(ww_a["text"].as_str().unwrap().contains("another session of yours"), "{ww_a:#}");

    // The hooks: what each agent is told carries no command or jargon either, and the feed's text is the hook's.
    let told_a = cat(&a, &da);
    let told_b = cat(&b, &db);
    for (c, x) in [(&told_a, "a"), (&told_b, "b")] {
        no_command_or_jargon(&c.context);
        for w in data(c) {
            no_command_or_jargon(w["text"].as_str().unwrap());
        }
        assert!(!c.context.contains("Fix the words"), "{x}: {}", c.context);
    }
    let hook_ww = data(&told_a).into_iter().find(|w| w["kind"] == "ww").unwrap_or_else(|| panic!("a's ww at its next hook: {}", told_a.context));
    assert_eq!(hook_ww["id"], ww_a["id"]);
    assert_eq!(hook_ww["text"], ww_a["text"], "the feed's text is the hook's");
    assert!(told_a.context.contains("- docs/words.txt: another session of yours just changed line 2, not committed yet, overlapping your edit of line 2."), "{}", told_a.context);
}
