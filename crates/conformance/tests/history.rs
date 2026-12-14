//! Conformance: `mascc history`, the offline anomaly checker: the dependency graph and Adya cycle classes over
//! histories recorded through the hook. (The cycle classification itself is a unit test of the
//! analysis.)

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use mascc_conformance::*;
use regex::Regex;
use serde_json::{json, Map, Value};

const FILES: &[(&str, &str)] = &[("x.py", "X = 1\n\n\n\nX2 = 1\n"), ("y.py", "Y = 1\n")];

static N: AtomicU64 = AtomicU64::new(0);

/// One tool call through the hook (a Claude Code payload), with a prompt id, and a disk change between Pre and Post.
fn call(sb: &Sandbox, session: &str, cwd: &Path, tool: &str, input: Value, prompt_id: Option<&str>, mutate: Option<&dyn Fn()>) {
    let n = N.fetch_add(1, Ordering::Relaxed) + 1;
    let mut base = Map::new();
    base.insert("session_id".into(), json!(session));
    base.insert("cwd".into(), json!(cwd.s()));
    base.insert("tool_name".into(), json!(tool));
    base.insert("tool_input".into(), input);
    base.insert("tool_use_id".into(), json!(format!("toolu_h_{}_{n}", std::process::id())));
    base.insert(
        "transcript_path".into(),
        json!(sb.home.join(".claude").join("projects").join("conformance").join(format!("{session}.jsonl")).s()),
    );
    base.insert("prompt_id".into(), json!(prompt_id.map(str::to_string).unwrap_or_else(|| format!("prompt-{session}"))));
    let mut pre = base.clone();
    pre.insert("hook_event_name".into(), json!("PreToolUse"));
    let r = sb.hook(&Value::Object(pre));
    assert_eq!(r.code, 0, "{}", r.stderr);
    if let Some(m) = mutate {
        m();
    }
    let mut post = base;
    post.insert("hook_event_name".into(), json!("PostToolUse"));
    post.insert("tool_response".into(), json!({}));
    let r = sb.hook(&Value::Object(post));
    assert_eq!(r.code, 0, "{}", r.stderr);
}

/// A Read of `rel` in workspace `wt`. `rel` may be an absolute path: another workspace's copy (TS: `path.relative(wt,
/// other)`, which `path.join(wt, …)` turns back into that absolute path).
fn read(sb: &Sandbox, session: &str, wt: &Path, rel: impl AsRef<Path>, extra: Value, prompt_id: Option<&str>) {
    let mut input = Map::new();
    input.insert("file_path".into(), json!(wt.join(rel).s()));
    if let Value::Object(x) = extra {
        input.extend(x);
    }
    call(sb, session, wt, "Read", Value::Object(input), prompt_id, None);
}

fn edit(sb: &Sandbox, session: &str, wt: &Path, rel: &str, from: &str, to: &str, prompt_id: Option<&str>) {
    let file = wt.join(rel);
    let mutate = || {
        let text = fs::read_to_string(&file).unwrap();
        fs::write(&file, text.replacen(from, to, 1)).unwrap();
    };
    call(sb, session, wt, "Edit", json!({"file_path": file.s(), "old_string": from, "new_string": to}), prompt_id, Some(&mutate));
}

fn write(sb: &Sandbox, session: &str, wt: &Path, rel: &str, next: &str) {
    let file = wt.join(rel);
    let mutate = || fs::write(&file, next).unwrap();
    call(sb, session, wt, "Write", json!({"file_path": file.s(), "content": next}), None, Some(&mutate));
}

fn history(sb: &Sandbox, args: &[&str]) -> Value {
    sb.json(&argv![cmd::HISTORY, args], &sb.main)
}

fn sandbox() -> Sandbox {
    Sandbox::with(RepoOptions::new().files(FILES))
}

fn ab(sb: &Sandbox) -> (PathBuf, PathBuf) {
    (sb.wt("a"), sb.wt("b"))
}

fn none() -> Value {
    json!({})
}

fn int(v: &Value) -> i64 {
    v.as_i64().unwrap_or_else(|| panic!("not an integer: {v}"))
}

// TS: 'independent work is serializable'
#[test]
fn independent_work_is_serializable() {
    let sb = sandbox();
    let (a, b) = ab(&sb);
    read(&sb, "alice", &a, "x.py", none(), None);
    edit(&sb, "alice", &a, "x.py", "X = 1", "X = 2", None);
    read(&sb, "bob", &b, "y.py", none(), None);
    edit(&sb, "bob", &b, "y.py", "Y = 1", "Y = 2", None);
    let h = history(&sb, &[]);
    assert_eq!(h["verdict"], "serializable");
    assert_eq!(h["transactions"].as_array().unwrap().len(), 2);
    assert_eq!(stable(&h["edges"]), stable(&json!({"ww": 0, "wr": 0, "rw": 0})));
}

// TS: 'write skew: each read what the other overwrote → G2 (allowed by SI, not serializable)'
#[test]
fn write_skew_each_read_what_the_other_overwrote_is_g2() {
    let sb = sandbox();
    let (a, b) = ab(&sb);
    read(&sb, "alice", &a, "x.py", none(), None);
    read(&sb, "bob", &b, "y.py", none(), None);
    edit(&sb, "alice", &a, "y.py", "Y = 1", "Y = 2", None);
    edit(&sb, "bob", &b, "x.py", "X = 1", "X = 3", None);
    let h = history(&sb, &[]);
    assert_eq!(h["counts"]["G2"], json!(1));
    assert_eq!(h["counts"]["G-single"], json!(0));
    assert_eq!(h["verdict"], "snapshot-isolation");
    let kinds: Vec<Value> = h["cycles"][0]["edges"].as_array().unwrap().iter().map(|e| e["kind"].clone()).collect();
    assert_eq!(kinds, vec![json!("rw"), json!("rw")]);
    assert_eq!(sb.mascc(&argv![cmd::HISTORY, "--exit-code"], &sb.main).code, 1);
}

// TS: 'lost update: both read and overwrote the same version → G-single (forbidden by SI)'
#[test]
fn lost_update_both_read_and_overwrote_the_same_version_is_g_single() {
    let sb = sandbox();
    let (a, b) = ab(&sb);
    read(&sb, "alice", &a, "x.py", none(), None);
    read(&sb, "bob", &b, "x.py", none(), None);
    edit(&sb, "alice", &a, "x.py", "X = 1", "X = 2", None);
    edit(&sb, "bob", &b, "x.py", "X = 1", "X = 3", None);
    let h = history(&sb, &[]);
    assert!(int(&h["counts"]["G-single"]) >= 1, "{}", to_json(&h["cycles"]));
    assert_eq!(h["verdict"], "below-snapshot-isolation");
    assert!(int(&h["edges"]["ww"]) >= 1);
}

// TS: 'circular dirty reads across workspaces → G1c'
#[test]
fn circular_dirty_reads_across_workspaces_is_g1c() {
    let sb = sandbox();
    let (a, b) = ab(&sb);
    edit(&sb, "alice", &a, "x.py", "X = 1", "X = 2", None);
    edit(&sb, "bob", &b, "y.py", "Y = 1", "Y = 2", None);
    read(&sb, "bob", &b, a.join("x.py"), none(), None); // bob reads alice's copy
    read(&sb, "alice", &a, b.join("y.py"), none(), None); // alice reads bob's copy
    let h = history(&sb, &[]);
    assert!(int(&h["edges"]["wr"]) >= 2);
    assert!(int(&h["counts"]["G1c"]) >= 1, "{}", serde_json::to_string_pretty(&h).unwrap());
}

// TS: 'the boundary policy changes the verdict on the same history (--compare)'
#[test]
fn the_boundary_policy_changes_the_verdict_on_the_same_history_compare() {
    let sb = sandbox();
    let (a, b) = ab(&sb);
    // alice: prompt p1 reads x; prompt p2 writes y. bob reads y, then writes x.
    read(&sb, "alice", &a, "x.py", none(), Some("p1"));
    read(&sb, "bob", &b, "y.py", none(), Some("q1"));
    edit(&sb, "bob", &b, "x.py", "X = 1", "X = 9", Some("q1"));
    edit(&sb, "alice", &a, "y.py", "Y = 1", "Y = 9", Some("p2"));
    assert_eq!(history(&sb, &[])["verdict"], "snapshot-isolation", "branch: alice is one transaction → G2");
    assert_eq!(history(&sb, &["--txn-policy", "prompt"])["verdict"], "serializable", "prompt: alice-p1 → bob → alice-p2 is acyclic");
    let res = sb.mascc(&argv![cmd::HISTORY, "--compare"], &sb.main);
    assert_eq!(res.code, 0, "{}", res.stderr);
    for p in ["branch", "session", "session-split", "prompt", "head-epoch"] {
        assert!(Regex::new(&format!(r"(?m)^{p}\s")).unwrap().is_match(&res.stdout), "{p}: {}", res.stdout);
    }
}

// TS: 'range granularity drops edges between disjoint lines of the same version'
#[test]
fn range_granularity_drops_edges_between_disjoint_lines_of_the_same_version() {
    let sb = sandbox();
    let (a, b) = ab(&sb);
    read(&sb, "alice", &a, "x.py", json!({"offset": 1, "limit": 1}), None); // L1
    read(&sb, "bob", &b, "y.py", none(), None);
    edit(&sb, "alice", &a, "y.py", "Y = 1", "Y = 2", None);
    edit(&sb, "bob", &b, "x.py", "X2 = 1", "X2 = 5", None); // L5
    assert_eq!(history(&sb, &[])["counts"]["G2"], json!(1), "file granularity: write skew");
    assert_eq!(history(&sb, &["--granularity", "range"])["verdict"], "serializable");
}

// TS: 'regression (benchmark): concurrent appends with Write are not overlapping writes at range granularity'
#[test]
fn regression_concurrent_appends_with_write_are_not_overlapping_writes_at_range_granularity() {
    let sb = sandbox();
    let (a, b) = ab(&sb);
    let append = |s: &str, wt: &Path, extra: &str| write(&sb, s, wt, "x.py", &(sb.read_file(wt, "x.py") + extra));
    // Both read the whole file, then each appends its own test at the end (the bench's caller tasks).
    read(&sb, "alice", &a, "x.py", none(), None);
    read(&sb, "bob", &b, "x.py", none(), None);
    append("alice", &a, "\nA = 1\n");
    append("bob", &b, "\nB = 1\n");
    let ranged = history(&sb, &["--granularity", "range"]);
    assert_eq!(ranged["verdict"], "serializable", "{}", to_json(&ranged["cycles"]));
    assert_eq!(ranged["edges"]["ww"], json!(0), "appends replace no existing lines");
    assert_eq!(history(&sb, &[])["counts"]["G-single"], json!(1), "file granularity stays conservative");
}

// TS: 'regression (benchmark): appends made against different versions of a file never form ww edges'
#[test]
fn regression_appends_made_against_different_versions_of_a_file_never_form_ww_edges() {
    let sb = sandbox();
    let (a, b) = ab(&sb);
    let append = |s: &str, wt: &Path, extra: &str| write(&sb, s, wt, "x.py", &(sb.read_file(wt, "x.py") + extra));
    edit(&sb, "bob", &b, "x.py", "X2 = 1", "X2 = 7", None); // bob's next write starts from a different version
    append("alice", &a, "\nA = 1\n");
    append("bob", &b, "\nB = 1\n");
    let h = history(&sb, &["--granularity", "range"]);
    assert_eq!(h["edges"]["ww"], json!(0), "insertions overwrite nothing");
    assert!(int(&history(&sb, &[])["edges"]["ww"]) >= 1, "file granularity still treats the file as one item");
}

// TS: 'an insertion inside lines another agent read is still an anti-dependency'
#[test]
fn an_insertion_inside_lines_another_agent_read_is_still_an_anti_dependency() {
    let sb = sandbox();
    let (a, b) = ab(&sb);
    read(&sb, "alice", &a, "x.py", none(), None); // L1-5
    read(&sb, "bob", &b, "y.py", none(), None);
    write(&sb, "bob", &b, "x.py", &sb.read_file(&b, "x.py").replacen("X = 1\n", "X = 1\nINSERTED = 0\n", 1)); // between L1 and L2
    edit(&sb, "alice", &a, "y.py", "Y = 1", "Y = 2", None);
    let h = history(&sb, &["--granularity", "range"]);
    assert_eq!(h["counts"]["G2"], json!(1), "{}", to_json(&h));
}

// TS: 'regression (benchmark): identical independent edits are not information flow'
#[test]
fn regression_identical_independent_edits_are_not_information_flow() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES).workspaces(&["a", "b", "c"]));
    let (b, c) = (sb.wt("b"), sb.wt("c"));
    // alice and carol independently make the same edit → identical blobs in two workspaces
    edit(&sb, "alice", &sb.wt("a"), "x.py", "X = 1", "X = 2", None);
    edit(&sb, "carol", &c, "x.py", "X = 1", "X = 2", None);
    // bob reads carol's copy: information flows from carol, not from alice
    read(&sb, "bob", &b, c.join("x.py"), none(), None);
    assert_eq!(history(&sb, &[])["edges"]["wr"], json!(1), "only carol → bob");
}

// TS: 'regression (benchmark): content that recurs after an overwrite already in my past is not an anti-dependency (ABA)'
#[test]
fn regression_content_that_recurs_after_an_overwrite_already_in_my_past_is_not_an_anti_dependency_aba() {
    let sb = sandbox();
    let (a, b) = ab(&sb);
    // alice overwrites x.py and her transaction completes before bob begins…
    edit(&sb, "alice", &a, "x.py", "X = 1", "X = 2", None);
    git(&a, &["commit", "-q", "-am", "alice"]);
    let landed = sb.mascc(cmd::LAND, &a);
    assert_eq!(landed.code, 0, "{}{}", landed.stdout, landed.stderr);
    // …so when bob later reads content equal to alice's pre-image, it is a recurrence, not a stale read of her past
    read(&sb, "bob", &b, "x.py", none(), None);
    edit(&sb, "bob", &b, "y.py", "Y = 1", "Y = 2", None);
    assert_eq!(int(&history(&sb, &["--committed"])["edges"]["rw"]) + int(&history(&sb, &[])["edges"]["rw"]), 0);
}

// TS: '--committed, --db on a copied store, and the human report'
#[test]
fn committed_db_on_a_copied_store_and_the_human_report() {
    let sb = sandbox();
    let (a, b) = ab(&sb);
    read(&sb, "alice", &a, "x.py", none(), None);
    read(&sb, "bob", &b, "y.py", none(), None);
    edit(&sb, "alice", &a, "y.py", "Y = 1", "Y = 2", None);
    edit(&sb, "bob", &b, "x.py", "X = 1", "X = 3", None);
    assert_eq!(history(&sb, &["--committed"])["transactions"].as_array().unwrap().len(), 0, "nothing committed yet");
    // A copy of the store file (and its write-ahead log), read outside any repository.
    let dir = tempfile::Builder::new().prefix("mascc-conf-hist-").tempdir().unwrap();
    let copy = dir.path().join("state.db");
    let store = sb.store_path();
    for suffix in ["", "-wal", "-shm"] {
        let from = PathBuf::from(format!("{}{suffix}", store.s()));
        if from.exists() {
            fs::copy(&from, format!("{}{suffix}", copy.s())).unwrap();
        }
    }
    let via_db = sb.mascc(&argv![cmd::HISTORY, "--json", "--db", &copy], dir.path());
    assert_eq!(via_db.code, 0, "{}", via_db.stderr);
    let report: Value = serde_json::from_str(&via_db.stdout).unwrap();
    assert_eq!(report["counts"]["G2"], json!(1));
    drop(dir);
    let human = sb.mascc(cmd::HISTORY, &sb.main).stdout;
    assert!(Regex::new(r"verdict {3}snapshot isolation, not serializable").unwrap().is_match(&human), "{human}");
    assert!(
        Regex::new(r"G2 +#\d+ wt-a\(a\) ─read-write anti-dependency\((x|y)\.py\)→ #\d+ wt-b\(b\) ─read-write anti-dependency\((x|y)\.py\)→ #\d+ wt-a\(a\)")
            .unwrap()
            .is_match(&human),
        "{human}"
    );
}
