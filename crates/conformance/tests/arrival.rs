//! Conformance: arrival notes (spec/hooks.md "Arrival notes", spec/policy.md `signals.arrival`). At a work's first
//! read or search in a directory, one note says who else changed files there (other open works, and works that landed
//! changes there since it began): who, which files, how many lines, how long ago. Once per work and directory, with
//! the read's own answer, never an interruption; silent when the agent is alone or the directory is quiet; off by
//! policy; in the host's data as kind `arrival`.
//!
//! Every other conformance test runs with `MASCC_TEST_ARRIVAL=off`; these unset it.

use mascc_conformance::anomaly_kit::local_policy;
use mascc_conformance::scenario::{land, NO_ARGS};
use mascc_conformance::*;
use serde_json::{json, Value};

const FILES: &[(&str, &str)] = &[
    ("ledger/post.py", "def post(entry):\n    return entry\n\n\ndef undo(entry):\n    return None\n"),
    ("ledger/fees.py", "RATE = 3\n"),
    ("ledger/sub/deep.py", "X = 1\n"),
    ("docs/guide.md", "# Guide\n\nIntro.\n"),
    ("README.md", "# demo\n"),
];

fn sandbox(policy: Option<Value>) -> Sandbox {
    let sb = Sandbox::with(RepoOptions::new().files(FILES).workspaces(&["a", "b", "c", "d"]));
    sb.unset_env(env::TEST_ARRIVAL);
    if let Some(p) = policy {
        local_policy(&sb, &p);
    }
    sb
}

fn agent<'a>(sb: &'a Sandbox, name: &str, ws: &str) -> ClaudeAgent<'a> {
    let a = ClaudeAgent::new(sb, name, sb.wt(ws)).env(env::AGENT, name);
    a.start();
    a
}

/// The arrival notes of a session, as queued: (path, message, delivered).
fn arrivals(sb: &Sandbox, session: &str) -> Vec<(String, String, bool)> {
    sb.sql("SELECT path, message, delivered_at FROM notification WHERE recipient_session = ? AND kind = 'arrival' ORDER BY id", &[json!(session)])
        .into_iter()
        .map(|n| (n["path"].as_str().unwrap_or_default().to_string(), n["message"].as_str().unwrap_or_default().to_string(), !n["delivered_at"].is_null()))
        .collect()
}

/// The lines of an answer that are arrival notes.
fn notes(context: &str) -> Vec<&str> {
    context.lines().filter(|l| l.contains("Others here:")).collect()
}

/// A search of one directory (Grep with a path), files_with_matches.
fn grep_in<'a>(a: &ClaudeAgent<'a>, dir: &str, pattern: &str) -> CallResult {
    let root = a.cwd.join(dir);
    a.call("Grep", json!({"pattern": pattern, "path": root.s(), "output_mode": "files_with_matches"}), || json!({"mode": "files_with_matches", "filenames": [], "numFiles": 0}))
}

#[test]
fn an_agent_alone_and_a_quiet_directory_hear_nothing() {
    let sb = sandbox(None);
    let alice = agent(&sb, "alice", "a");
    // Alone: reads and searches everywhere, no note, nothing queued.
    for f in ["ledger/post.py", "docs/guide.md", "README.md"] {
        assert_eq!(alice.read(f).context, "", "{f}");
    }
    alice.edit("ledger/post.py", "return entry", "return entry or {}");
    assert_eq!(grep_in(&alice, "docs", "Guide").context, "");
    assert!(arrivals(&sb, "alice").is_empty());

    // Bob arrives in ledger/, where alice is changing post.py; his first read in docs/, a quiet directory, says nothing.
    let bob = agent(&sb, "bob", "b");
    assert_eq!(bob.read("docs/guide.md").context, "", "nobody changed a file in docs/");
    assert_eq!(bob.read("README.md").context, "", "nor in the top directory");
    // Not recursive: ledger/sub/ is another directory, where nobody changed anything.
    assert_eq!(bob.read("ledger/sub/deep.py").context, "", "ledger/sub/ is not ledger/");
    assert!(arrivals(&sb, "bob").is_empty());
}

#[test]
fn the_first_read_in_a_directory_names_who_changes_what_there_once() {
    let sb = sandbox(None);
    let alice = agent(&sb, "alice", "a");
    let bob = agent(&sb, "bob", "b");
    alice.edit("ledger/post.py", "return entry", "return entry or {}\n    # checked");

    let first = bob.read("ledger/fees.py");
    let got = notes(&first.context);
    assert_eq!(got.len(), 1, "one note at the first read in ledger/:\n{}", first.context);
    assert!(
        got[0].starts_with("- [low] ledger/: Others here: alice (workspace wt-a, branch a) is changing ledger/post.py (2 lines), ")
            && (got[0].ends_with("just now.") || got[0].ends_with(" s ago.")),
        "who, which file, how many lines, how long ago: {}",
        got[0]
    );
    assert!(first.post.as_ref().is_some_and(|p| p.context.contains("Others here:")) && !first.pre.context.contains("Others here:"), "with the read's own answer");
    assert!(first.context.starts_with("[mascc] 1 warning about parallel work"), "counted in the delivery: {}", first.context);

    // Once per work and directory: not at the next read there, nor at a search there, even after more changes.
    alice.edit("ledger/fees.py", "RATE = 3", "RATE = 4");
    assert!(notes(&bob.read("ledger/post.py").context).is_empty());
    assert!(notes(&grep_in(&bob, "ledger", "RATE").context).is_empty());
    assert_eq!(arrivals(&sb, "bob").len(), 1);

    // A search is an arrival at the directory it searched.
    let carol = agent(&sb, "carol", "c");
    let searched = grep_in(&carol, "ledger", "post");
    let got = notes(&searched.context);
    assert_eq!(got.len(), 1, "{}", searched.context);
    assert!(got[0].contains("alice (workspace wt-a, branch a) is changing ledger/fees.py (1 line) and ledger/post.py (2 lines), "), "the most recently changed file first: {}", got[0]);
    // The writer itself hears nothing of its own work.
    assert!(arrivals(&sb, "alice").is_empty(), "{:?}", arrivals(&sb, "alice"));
}

#[test]
fn landed_works_since_the_work_began_are_named_and_older_or_ended_ones_are_not() {
    let sb = sandbox(None);
    // Dave landed a change to ledger/ before bob's work began: it is in bob's base, not news.
    let dave = agent(&sb, "dave", "d");
    dave.edit("ledger/fees.py", "RATE = 3", "RATE = 5");
    dave.commit("fees");
    assert_eq!(land(&sb, sb.wt("d"), NO_ARGS).result, "landed");

    let bob = agent(&sb, "bob", "b");
    bob.read("README.md");
    // Carol lands a change to ledger/ after bob began; alice's open work in ledger/ is abandoned.
    let carol = agent(&sb, "carol", "c");
    carol.edit("ledger/post.py", "return None", "return entry");
    carol.commit("undo");
    assert_eq!(land(&sb, sb.wt("c"), NO_ARGS).result, "landed");
    let alice = agent(&sb, "alice", "a");
    alice.edit("ledger/post.py", "return entry", "return []");
    let r = sb.mascc(&["abort"], sb.wt("a"));
    assert_eq!(r.code, 0, "abort: {}{}", r.stdout, r.stderr);

    let told = bob.read("ledger/fees.py");
    let got = notes(&told.context);
    assert_eq!(got.len(), 1, "{}", told.context);
    assert!(got[0].contains("carol (workspace wt-c, branch c) landed changes to ledger/post.py (1 line), "), "{}", got[0]);
    assert!(!got[0].contains("dave") && !got[0].contains("alice"), "not before bob began, not an aborted work: {}", got[0]);
}

#[test]
fn the_readers_own_other_work_is_named_as_such() {
    let sb = sandbox(None);
    let mine = ClaudeAgent::new(&sb, "s-other", sb.wt("a")).env(env::AGENT, "builder");
    mine.start();
    mine.edit("ledger/post.py", "return entry", "return entry or {}");
    let me = ClaudeAgent::new(&sb, "s-me", sb.wt("b")).env(env::AGENT, "builder");
    me.start();
    let got = me.read("ledger/fees.py").context;
    assert!(got.contains("ledger/: Others here: your own other work, \"a\" is changing ledger/post.py (1 line), "), "{got}");
}

#[test]
fn off_by_policy_and_with_warnings_off() {
    for policy in [json!({"signals": {"arrival": false}}), json!({"warn": {"enabled": false}})] {
        let sb = sandbox(Some(policy.clone()));
        let alice = agent(&sb, "alice", "a");
        let bob = agent(&sb, "bob", "b");
        alice.edit("ledger/post.py", "return entry", "return entry or {}");
        assert!(notes(&bob.read("ledger/fees.py").context).is_empty(), "{policy}");
        assert!(arrivals(&sb, "bob").is_empty(), "{policy}: nothing queued");
    }
}

#[test]
fn it_never_takes_a_warnings_place_and_waits_for_the_next_break_when_the_answer_is_full() {
    let sb = sandbox(Some(json!({"warn": {"max_per_delivery": 1}})));
    let alice = agent(&sb, "alice", "a");
    let bob = agent(&sb, "bob", "b");
    // Alice changes docs/guide.md; bob's first read in docs/ reads her change: the stale read and the note are for the
    // read's own answer, where one fits. The warning takes it; the note waits, counted as one more.
    alice.edit("docs/guide.md", "Intro.", "Intro, longer.");
    let full = bob.read("docs/guide.md");
    let post = full.post.as_ref().map(|p| p.context.clone()).unwrap_or_default();
    assert!(post.contains("[stale_read]") && post.contains("- …and 1 more") && !full.context.contains("Others here:"), "{}", full.context);
    let queued = arrivals(&sb, "bob");
    assert_eq!(queued.len(), 1, "{queued:?}");
    assert!(!queued[0].2, "still queued: {queued:?}");
    // The next natural break (a commit) brings it.
    bob.edit("README.md", "# demo", "# demo app");
    let at_break = bob.commit("title");
    assert!(at_break.context.contains("docs/: Others here: alice"), "{}", at_break.context);
}

#[test]
fn a_host_gets_it_as_data_of_kind_arrival_that_never_wakes_a_session() {
    let sb = sandbox(None);
    let alice = agent(&sb, "alice", "a");
    let bob = ClaudeAgent::new(&sb, "bob", sb.wt("b")).env(env::AGENT, "bob").env("MASCC_ANSWER", "full");
    bob.start();
    alice.edit("ledger/post.py", "return entry", "return entry or {}");
    let r = bob.read("ledger/fees.py");
    let post = r.post.as_ref().expect("a post");
    let a: Value = serde_json::from_str(&post.stdout).unwrap_or_else(|e| panic!("{e}: {}", post.stdout));
    let ws = a["mascc"]["warnings"].as_array().unwrap_or_else(|| panic!("{a}"));
    assert_eq!(ws.len(), 1, "{a:#}");
    let w = &ws[0];
    assert_eq!(
        (w["kind"].as_str(), w["severity"].as_str(), w["delivery"].as_str(), w["tier"].as_str(), w["path"].as_str(), w["label"].as_str()),
        (Some("arrival"), Some("awareness"), Some("digest"), Some("arrival"), Some("ledger/"), Some("others working here")),
        "{w:#}"
    );
    assert!(w["other"].is_null() && w["lines"].is_null(), "several works, in `arrival`: {w:#}");
    assert_eq!(w["arrival"]["area"], json!("ledger/"));
    assert_eq!(w["arrival"]["paths"], json!(["ledger/post.py"]));
    let o = &w["arrival"]["others"][0];
    assert_eq!((o["agent"].as_str(), o["state"].as_str(), o["files"][0]["path"].as_str(), o["files"][0]["lines"].as_i64()), (Some("alice"), Some("uncommitted"), Some("ledger/post.py"), Some(1)), "{w:#}");
    assert!(o["at"].as_i64().is_some(), "{w:#}");
    assert!(w["text"].as_str().is_some_and(|t| t.starts_with("ledger/: Others here: alice")), "{w:#}");

    // The feed lists it only while it is queued: once delivered, it is gone.
    let feed = sb.mascc(&argv!["findings", "--all", "--json"], sb.wt("b"));
    assert_eq!(feed.code, 0, "{}{}", feed.stdout, feed.stderr);
    assert!(!feed.stdout.contains("\"arrival\""), "delivered, so not in the feed: {}", feed.stdout);
}

#[test]
fn with_the_tiers_on_it_comes_with_the_read_and_is_no_interruption() {
    let sb = sandbox(None);
    sb.unset_env(env::TEST_TIERS);
    let alice = agent(&sb, "alice", "a");
    let bob = agent(&sb, "bob", "b");
    alice.edit("ledger/post.py", "return entry", "return entry or {}");
    let told = bob.read("ledger/fees.py");
    assert!(told.context.contains("ledger/: Others here: alice"), "a digest that its own read's answer is a break for: {}", told.context);
    let counted = sb.sql("SELECT value FROM meta WHERE key LIKE 'signals:interrupts:%'", &[]);
    assert!(counted.iter().all(|v| v["value"].as_str().is_none_or(|s| s.trim().is_empty() || s == "[]")), "not counted as an interruption: {counted:?}");
}

/// A host's checkout of main, attached as `task` with labels.
fn attached<'a>(sb: &'a Sandbox, name: &str, task: &str, labels: &[&str], agent_name: &str) -> ClaudeAgent<'a> {
    let dir = sb.base.join("host").join(name);
    std::fs::create_dir_all(&dir).unwrap();
    let head = git(&sb.main, &["rev-parse", "main"]);
    for f in git(&sb.main, &["ls-tree", "-r", "--name-only", &head]).lines() {
        sb.write_file(&dir, f, &format!("{}\n", git(&sb.main, &["show", &format!("{head}:{f}")])));
    }
    git(&dir, &["init", "-q", "-b", "work"]);
    git(&dir, &["add", "-A"]);
    git(&dir, &["-c", "user.name=host", "-c", "user.email=host@example.com", "commit", "-q", "-m", "attempt"]);
    let mut args = vec!["workspace", "attach", dir.s(), "--repo", sb.main.s(), "--base", &head, "--task", task, "--json"];
    args.extend_from_slice(labels);
    let r = sb.mascc(&args, &sb.base);
    assert_eq!(r.code, 0, "attach: {}{}", r.stdout, r.stderr);
    let id = serde_json::from_str::<Value>(&r.stdout).unwrap()["id"].as_str().unwrap().to_string();
    let a = ClaudeAgent::new(sb, name, &dir).env("MASCC_REPO", sb.main.s()).env("MASCC_WORKSPACE", &id).env(env::AGENT, agent_name).env(env::TASK, task);
    a.start();
    a
}

#[test]
fn attached_works_are_named_by_their_labels_and_their_agents_read_no_codes() {
    let sb = sandbox(None);
    let reviewer = attached(&sb, "s-rev", "tag/work/1", &["--agent", "reviewer", "--title", "Billing", "--for", "Alice"], "reviewer");
    reviewer.edit("ledger/post.py", "return entry", "return entry or {}");
    // A worktree's agent: the attached work by its agent and labels, never its task key or directory.
    let bob = agent(&sb, "bob", "b");
    let got = bob.read("ledger/fees.py").context;
    assert!(got.contains("- [low] ledger/: Others here: reviewer (for Alice; \"Billing\") is changing ledger/post.py (1 line), "), "{got}");
    assert!(!got.contains("tag/work/1"), "{got}");
    // Another attached work for the same requester: no severity, and no `for Alice` (its own requester).
    let builder = attached(&sb, "s-bld", "tag/work/2", &["--agent", "builder", "--title", "Docs", "--for", "Alice"], "builder");
    let got = builder.read("ledger/fees.py").context;
    assert!(got.contains("- ledger/: Others here: reviewer (\"Billing\") is changing ledger/post.py (1 line), "), "{got}");
    assert!(!got.contains("[low]") && !got.contains("mascc "), "no codes, no commands: {got}");
}

/// Percentile `p` (0–100) of `xs`, in ms.
fn percentile(xs: &[u128], p: usize) -> u128 {
    let mut v = xs.to_vec();
    v.sort_unstable();
    v[(v.len() * p / 100).min(v.len() - 1)]
}

/// The cost (spec/hooks.md "Arrival notes"): an attached work's PostToolUse and PostToolBatch at its first read in
/// each of 60 directories, in a repository with 50 other open works (30 of the directories busy with 5 works each),
/// with arrival notes on and off. Budget: PostToolUse + PostToolBatch under 150 ms at p95. A busy machine fails it
/// without a regression: run on a quiet one (`cargo test --release -p mascc-conformance --test arrival -- --ignored
/// --nocapture`).
#[test]
#[ignore = "measures speed: run on a quiet machine"]
fn first_reads_with_fifty_open_works_stay_in_the_hook_budget() {
    let dirs: Vec<String> = (0..60).map(|i| format!("d{i:02}")).collect();
    let files: Vec<(String, String)> = dirs.iter().map(|d| (format!("{d}/f.py"), "A = 1\nB = 2\nC = 3\nD = 4\nE = 5\n".to_string())).collect();
    let files: Vec<(&str, &str)> = files.iter().map(|(p, t)| (p.as_str(), t.as_str())).collect();
    let names: Vec<String> = (0..50).map(|i| format!("w{i:02}")).collect();
    let ws: Vec<&str> = names.iter().map(String::as_str).collect();
    let sb = Sandbox::with(RepoOptions::new().files(&files).workspaces(&ws));
    sb.unset_env(env::TEST_ARRIVAL);
    for (i, w) in ws.iter().enumerate() {
        let a = ClaudeAgent::new(&sb, w, sb.wt(w)).env(env::AGENT, w);
        a.start();
        a.edit(&format!("d{:02}/f.py", i % 10), "B = 2", &format!("B = {i}"));
        a.edit(&format!("d{:02}/f.py", 10 + i % 20), "D = 4", &format!("D = {i}"));
    }
    let mut report = String::new();
    for (name, arrival) in [("on", true), ("off", false)] {
        let mut r = attached(&sb, &format!("reader-{name}"), &format!("t/{name}"), &["--agent", "reader"], "reader");
        if !arrival {
            r = r.env(env::TEST_ARRIVAL, "off");
        }
        let (mut post, mut both, mut said) = (vec![], vec![], 0);
        for d in &dirs {
            let file = r.cwd.join(format!("{d}/f.py"));
            let (_, pc) = r.pre("Read", json!({"file_path": file.s()}));
            let p = r.post(&pc, json!({"type": "text", "file": {"filePath": file.s(), "content": "A = 1\n", "numLines": 5, "startLine": 1, "totalLines": 5}}));
            let b = r.batch(&[&pc]);
            said += usize::from(p.context.contains("Others here:"));
            if std::env::var("ARRIVAL_DEBUG").is_ok() {
                eprintln!("{d}: {}", p.context.lines().last().unwrap_or(""));
            }
            post.push(p.ms);
            both.push(p.ms + b.ms);
        }
        report.push_str(&format!(
            "arrival {name}: notes {said} with the read; PostToolUse p50 {} p95 {} ms; PostToolUse+PostToolBatch p50 {} p95 {} max {} ms\n",
            percentile(&post, 50),
            percentile(&post, 95),
            percentile(&both, 50),
            percentile(&both, 95),
            percentile(&both, 100)
        ));
        // A note for each busy directory, none for a quiet one; in the ten directories five works changed, their
        // warnings fill the read's answer and the note waits for a break.
        let queued = arrivals(&sb, &format!("reader-{name}")).len();
        assert_eq!((said, queued), if arrival { (20, 30) } else { (0, 0) }, "{report}");
        assert!(percentile(&both, 95) < 150, "{report}");
    }
    eprintln!("{report}");
}
