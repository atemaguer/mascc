//! Signals for any text file (spec/policy.md `warn.relevance` and `signals`, spec/hooks.md "Warning
//! delivery"): names relevance for files without a parser (a Markdown heading renamed under a link to it, a YAML key
//! renamed under code that reads it, an unrelated edit in the same file), the envelope of every warning, the hunks
//! that concern the agent, the delivery levels and subscriptions (the tiers and the ceiling: tests/tiers.rs).

use mascc_conformance::anomaly_kit::local_policy;
use mascc_conformance::*;
use regex::Regex;
use serde_json::{json, Value};

const GUIDE: &str = "# Guide\n\nIntro.\n\n## Install\n\nRun make.\n\n## Usage\n\nCall the tool.\n\nRun it.\n";
const README: &str = "# demo\n\nSee the guide.\n";
const CONFIG: &str = "db_host: localhost\nport: 5432\n";
const APP: &str = "def connect(cfg):\n    return cfg[\"port\"]\n";

fn files() -> Vec<(&'static str, &'static str)> {
    vec![("docs/guide.md", GUIDE), ("README.md", README), ("config.yaml", CONFIG), ("app.py", APP)]
}

fn re(s: &str) -> Regex {
    Regex::new(s).unwrap_or_else(|e| panic!("regex {s}: {e}"))
}

fn assert_match(text: &str, pattern: &str) {
    assert!(re(pattern).is_match(text), "/{pattern}/ in:\n{text}");
}

fn agents(sb: &Sandbox) -> (ClaudeAgent<'_>, ClaudeAgent<'_>) {
    let alice = ClaudeAgent::new(sb, "alice", sb.wt("a")).env(env::AGENT, "alice");
    let bob = ClaudeAgent::new(sb, "bob", sb.wt("b")).env(env::AGENT, "bob");
    alice.start();
    bob.start();
    (alice, bob)
}

fn sandbox(policy: Option<Value>) -> Sandbox {
    let sb = Sandbox::with(RepoOptions::new().files(&files()));
    if let Some(p) = policy {
        local_policy(&sb, &p);
    }
    sb
}

/// A call that reads nothing of interest: it takes the next delivery.
fn poke(a: &ClaudeAgent) -> String {
    a.call("Glob", json!({"pattern": "*.none"}), || json!({"filenames": [], "durationMs": 1, "numFiles": 0, "truncated": false})).pre.context
}

#[derive(Debug)]
struct Note {
    severity: String,
    kind: String,
    message: String,
    delivered: bool,
    detail: Value,
}

fn notes(sb: &Sandbox, session: &str) -> Vec<Note> {
    sb.sql("SELECT severity, kind, message, delivered_at, detail_json FROM notification WHERE recipient_session = ? ORDER BY id", &[json!(session)])
        .into_iter()
        .map(|n| Note {
            severity: n["severity"].as_str().unwrap_or_default().to_string(),
            kind: n["kind"].as_str().unwrap_or_default().to_string(),
            message: n["message"].as_str().unwrap_or_default().to_string(),
            delivered: !n["delivered_at"].is_null(),
            detail: serde_json::from_str(n["detail_json"].as_str().unwrap_or("{}")).unwrap(),
        })
        .collect()
}

// ---------------------------------------------------------------- names

#[test]
fn names_a_heading_renamed_while_another_agent_links_to_its_old_anchor_warns_the_linker_with_the_hunk() {
    for order in ["rename first", "link first"] {
        let sb = sandbox(None);
        let (alice, bob) = agents(&sb);
        let rename = || bob.edit("docs/guide.md", "## Install", "## Setup");
        let link = || alice.edit("README.md", "See the guide.", "See the guide.\n\nInstall: [guide](docs/guide.md#install).");
        let told = if order == "rename first" {
            rename();
            link().context
        } else {
            link();
            rename();
            poke(&alice)
        };
        let items = warning_items(&told);
        assert_eq!(items.len(), 1, "{order}: {told}");
        assert_eq!(
            items[0],
            "- [high] docs/guide.md: bob (workspace wt-b, branch b) changed line 5 in their uncommitted work (removes `#install`; adds `#setup`). Your README.md line 5 refers to `#install`. [stale_read]",
            "{order}"
        );
        let ns = notes(&sb, "alice");
        let n = ns.iter().find(|n| n.detail["precision"] == "names").expect("a names warning");
        assert_eq!(n.kind, "stale_read");
        assert_eq!(n.detail["why"][0], json!({"path": "README.md", "lines": [5, 5], "how": "uses", "word": "#install"}));
        assert_eq!(n.detail["hunks"][0]["header"], "@@ -5,1 +5,1 @@");
        assert_eq!(n.detail["hunks"][0]["lines"], json!([" Intro.", " ", "-## Install", "+## Setup", " ", " Run make."]));
        assert_eq!(n.detail["more_hunks"], 0);
        // bob is told that alice's new link refers to the heading his change renames (the outgoing direction).
        let b = notes(&sb, "bob");
        assert_eq!(b.len(), 1, "{order}: {b:?}");
        assert_eq!((b[0].kind.as_str(), b[0].severity.as_str(), b[0].detail["direction"].as_str()), ("write_skew", "high", Some("outgoing")), "{order}");
        assert_eq!(
            b[0].message,
            "README.md: alice (workspace wt-a, branch a) added lines 4–5 in their uncommitted work, with a reference to `#install`, which your change removes or renames (docs/guide.md line 5). When both land, that reference will break: tell them, or keep the old name.",
            "{order}"
        );
    }
}

#[test]
fn names_a_yaml_key_renamed_while_another_agents_code_reads_it_is_warned_both_orders() {
    for order in ["rename first", "code first"] {
        let sb = sandbox(None);
        let (alice, bob) = agents(&sb);
        let rename = || bob.edit("config.yaml", "db_host: localhost", "database_host: localhost");
        let code = || alice.edit("app.py", "    return cfg[\"port\"]", "    host = cfg[\"db_host\"]\n    return host, cfg[\"port\"]");
        let told = if order == "rename first" {
            rename();
            code().context
        } else {
            code();
            rename();
            poke(&alice)
        };
        assert_match(
            &told,
            r"- \[high\] config\.yaml: bob \(workspace wt-b, branch b\) changed line 1 in their uncommitted work \(removes `db_host`; adds `database_host`\)\. Your app\.py line 2 refers to `db_host`\. \[stale_read\]",
        );
    }
}

// The recorded text sweeps (2026-11-26): 56-69% of names warnings went to tasks outside
// the known pair, matched on prose words (`feature`, `described`, `depends`, `number`; `isinstance` in Python).
#[test]
fn names_a_prose_word_two_paragraphs_share_is_not_a_name() {
    let sb = Sandbox::with(RepoOptions::new().files(&[("docs/a.md", "# A\n\nThis page is short.\n"), ("docs/b.md", "# B\n\nIntro.\n")]));
    let (alice, bob) = agents(&sb);
    alice.edit("docs/b.md", "Intro.", "Intro.\n\nThe feature is described in the guide; the number of files depends on it.");
    bob.edit("docs/a.md", "This page is short.", "This page is described in detail: the number of files depends on the feature.");
    assert_eq!(poke(&alice), "");
    assert!(notes(&sb, "alice").is_empty(), "{:?}", notes(&sb, "alice"));
    // A name in the same sentence is one: a link to the section bob renames.
    bob.edit("docs/a.md", "# A", "# Overview");
    let told = alice.edit("docs/b.md", "Intro.", "Intro, see [A](a.md#a).").context;
    assert_match(&told, r"- \[high\] docs/a\.md: bob .* \(removes `#a`; adds `#overview`\)\. Your docs/b\.md line 3 refers to `#a`\. \[stale_read\]");
}

#[test]
fn names_two_tests_that_both_call_a_builtin_do_not_concern_each_other() {
    let test = |n: &str| format!("from pkg.m{n} import feat{n}\n\n\ndef test_m{n}():\n    assert feat{n}(1) == 1\n");
    let sb = Sandbox::with(RepoOptions::new().files(&[("tests/test_m0.py", &test("0")), ("tests/test_m1.py", &test("1"))]));
    local_policy(&sb, &json!({"warn": {"relevance": "names"}}));
    let (alice, bob) = agents(&sb);
    alice.edit("tests/test_m0.py", "    assert feat0(1) == 1", "    assert feat0(1) == 1\n    assert isinstance(feat0(2), int)");
    bob.edit("tests/test_m1.py", "    assert feat1(1) == 1", "    assert feat1(1) == 1\n    assert isinstance(feat1(2), int)");
    assert_eq!(poke(&alice), "");
    assert!(notes(&sb, "alice").is_empty() && notes(&sb, "bob").is_empty());
}

// In real use, about half of the live stale reads matched only on a name the two works share without one using
// the other's code: a local variable (`cursor`, `n`), a method of the standard library (`as_str`), a type (`u64`), a
// private helper of another file (`now_ms`). In code only a definition of the change concerns another file's lines.
#[test]
fn names_shared_locals_methods_types_and_private_helpers_are_not_names_a_changed_pub_fn_is() {
    let store = "pub fn open_store(path: &str) -> u64 {\n    let cursor = path.len() as u64;\n    cursor\n}\n";
    let ids = "fn now_ms() -> u64 {\n    0\n}\n";
    let app = "pub fn run(name: &str) {\n}\n";
    let sb = Sandbox::with(RepoOptions::new().files(&[("src/store.rs", store), ("src/ids.rs", ids), ("src/app.rs", app)]));
    let (alice, bob) = agents(&sb);
    alice.edit("src/app.rs", "pub fn run(name: &str) {\n}", "pub fn run(name: &str) {\n    let cursor = name.as_str().len() as u64;\n    let t = now_ms();\n}");
    bob.edit("src/store.rs", "    let cursor = path.len() as u64;\n    cursor", "    let n = path.as_str().len() as u32;\n    n as u64");
    bob.edit("src/ids.rs", "fn now_ms() -> u64 {", "fn now_ms() -> i64 {");
    assert_eq!(poke(&alice), "");
    assert!(notes(&sb, "alice").is_empty(), "{:?}", notes(&sb, "alice"));
    // A changed signature of a public function her code calls: told, by the function's name.
    alice.edit("src/app.rs", "    let t = now_ms();", "    let t = now_ms();\n    let s = open_store(name);");
    bob.edit("src/store.rs", "pub fn open_store(path: &str) -> u64 {", "pub fn open_store(path: &str, create: bool) -> u64 {");
    assert_match(
        &poke(&alice),
        r"- \[medium\] src/store\.rs: bob .* changed lines 1–3 in their uncommitted work \(on lines with `open_store`\)\. Your src/app\.rs line 4 refers to `open_store`\. \[stale_read\]",
    );
    // A read of the lines a change touches is still told, whatever their names.
    let sb = Sandbox::with(RepoOptions::new().files(&[("src/store.rs", store), ("src/app.rs", app)]));
    let (alice, bob) = agents(&sb);
    alice.read("src/store.rs");
    alice.edit("src/app.rs", "pub fn run(name: &str) {\n}", "pub fn run(name: &str) {\n    let n = 1;\n}");
    bob.edit("src/store.rs", "    let cursor = path.len() as u64;", "    let cursor = path.len() as u64 + 1;");
    assert_match(&poke(&alice), r"- \[high\] src/store\.rs: bob .* changed line 2 in their uncommitted work\. You read lines 1–4 of it\. \[stale_read\]");
}

// A stale read seen in real use linked two works only by `drop`. One work's test called std's
// `drop(x)`; the other added `impl Drop for Flock { fn drop(&mut self) { .. } }`, whose `fn drop` counted as a new
// definition. An item of an `impl Trait for Type` block is the trait's: when the repository does not define the trait,
// it is not a name of the repository and links no one. An item of a trait the repository defines still does.
#[test]
fn names_an_item_of_a_trait_defined_outside_the_repository_links_no_one_one_of_its_own_traits_does() {
    let lock = "pub struct Flock(std::fs::File);\n";
    let store = "pub trait Store {\n    fn close(&mut self);\n}\n";
    let sqlite = "pub struct Sqlite;\n\nimpl Store for Sqlite {\n    fn close(&mut self) {\n    }\n}\n";
    let wait = "pub fn wait(x: Vec<u8>, db: &mut dyn Store) {\n}\n";
    let sb = Sandbox::with(RepoOptions::new().files(&[("src/lock.rs", lock), ("src/store.rs", store), ("src/sqlite.rs", sqlite), ("src/wait.rs", wait)]));
    let (alice, bob) = agents(&sb);
    alice.edit("src/wait.rs", "db: &mut dyn Store) {\n}", "db: &mut dyn Store) {\n    drop(x);\n    db.close();\n}");
    bob.edit(
        "src/lock.rs",
        "pub struct Flock(std::fs::File);\n",
        "pub struct Flock(std::fs::File);\n\nimpl Drop for Flock {\n    fn drop(&mut self) {\n        let guard = self.0.try_clone();\n        drop(guard);\n    }\n}\n",
    );
    assert_eq!(poke(&alice), "");
    assert!(notes(&sb, "alice").is_empty(), "{:?}", notes(&sb, "alice"));
    // The signature of a method of the repository's own trait changes: her call of it is told, as before.
    bob.edit("src/sqlite.rs", "    fn close(&mut self) {", "    fn close(&mut self, force: bool) {");
    let told = poke(&alice);
    assert_match(&told, r"src/sqlite\.rs: bob .* \(on lines with `close`\)\. Your src/wait\.rs line 3 refers to `close`\. \[stale_read\]");
    assert!(!told.contains("src/lock.rs"), "{told}");
}

// Dogfood 2026-12-07 (sdk-unavailable): a stale read tied the word `drop` in a Python test (a string in a fake board's
// failure modes) to Rust code. A definition of code links only lines of code of its own language (and prose and
// settings): a Rust `fn drop` added or removed concerns no Python or TypeScript line, string, kwarg or identifier; a
// Rust line that calls it still is told.
#[test]
fn names_a_definition_of_code_links_only_lines_of_its_own_language() {
    let lib = "pub struct Board;\n\npub fn drop_all(board: &mut Board) {\n}\n";
    let py = "def test_board(board):\n    pass\n";
    let ts = "export function run(board: Board) {\n}\n";
    let other = "pub fn close(board: &mut Board) {\n}\n";
    let sb = Sandbox::with(RepoOptions::new().files(&[("src/board.rs", lib), ("sdk/python/tests/test_board.py", py), ("sdk/typescript/src/run.ts", ts), ("src/other.rs", other)]));
    let (alice, bob) = agents(&sb);
    alice.edit(
        "sdk/python/tests/test_board.py",
        "    pass\n",
        "    fail = {'drop': True, \"drop_all\": False}\n    board.configure(drop=True, drop_all=fail)\n    drop(board)\n    drop_all(board)\n",
    );
    alice.edit("sdk/typescript/src/run.ts", "board: Board) {\n", "board: Board) {\n  drop(board);\n  board.drop_all({ drop_all: true });\n");
    // Bob adds a Rust `fn drop` and renames `drop_all` away.
    bob.edit("src/board.rs", "pub fn drop_all(board: &mut Board) {\n}\n", "pub fn drop(board: Board) {\n}\n\npub fn drop_every(board: &mut Board) {\n}\n");
    assert_eq!(poke(&alice), "");
    assert!(notes(&sb, "alice").is_empty(), "{:?}", notes(&sb, "alice"));
    // A Rust line of hers calls them: she is told of that line, and bob (whose change removes `drop_all`) of hers;
    // neither of the Python or TypeScript lines.
    alice.edit("src/other.rs", "board: &mut Board) {\n", "board: &mut Board) {\n    drop(board);\n    drop_all(board);\n");
    let told: Vec<String> = notes(&sb, "alice").into_iter().map(|n| format!("{} {}", n.kind, n.message)).collect();
    assert_eq!(told.len(), 1, "{told:?}");
    assert_match(&told[0], r"^stale_read src/board\.rs: bob .* \(removes `drop_all`; adds `drop`, `drop_every`\)\. Your src/other\.rs line 2 refers to `drop`; your src/other\.rs line 3 refers to `drop_all`\.$");
    let skew: Vec<String> = notes(&sb, "bob").into_iter().map(|n| format!("{} {}", n.kind, n.message)).collect();
    assert_eq!(skew.len(), 1, "{skew:?}");
    assert_match(&skew[0], r"^write_skew src/other\.rs: alice .* a reference to `drop_all`, which your change removes or renames");
}

#[test]
fn names_a_setting_moved_into_a_nested_key_warns_the_page_that_names_it() {
    let sb = Sandbox::with(RepoOptions::new().files(&[("config/cache.json", "{\n  \"backend\": \"memory\",\n  \"ttl_seconds\": 300\n}\n"), ("docs/cache.md", "# Caching\n\nIntro.\n")]));
    let (alice, bob) = agents(&sb);
    alice.edit("docs/cache.md", "Intro.", "Intro.\n\nEntries expire after `cache.ttl_seconds` seconds.");
    bob.write("config/cache.json", "{\n  \"backend\": \"memory\",\n  \"ttl\": {\n    \"seconds\": 300\n  }\n}\n");
    assert_match(
        &poke(&alice),
        r"- \[high\] config/cache\.json: bob .* changed lines? 3.* \(removes `ttl_seconds`; adds `ttl`, `ttl\.seconds`\)\. Your docs/cache\.md line 5 refers to `ttl_seconds`\. \[stale_read\]",
    );
}

#[test]
fn names_an_unrelated_edit_in_the_same_file_is_not_warned_in_names_mode_and_is_warned_in_lines_mode() {
    for relevance in ["auto", "names", "lines"] {
        let sb = sandbox(Some(json!({"warn": {"relevance": relevance}})));
        let (alice, bob) = agents(&sb);
        alice.edit("docs/guide.md", "Run it.", "Run it twice.");
        let b = bob.edit("docs/guide.md", "Intro.", "Introduction text.").context;
        let a = poke(&alice);
        if relevance == "lines" {
            assert_match(&a, r"\[low\] docs/guide\.md: bob .* just changed L3 in their uncommitted work, a file you are also changing \(other lines\)");
            assert_match(&b, r"\[low\] docs/guide\.md: alice .* is also changing other lines of this file \(L13\)");
        } else {
            assert_eq!((a.as_str(), b.as_str()), ("", ""), "{relevance}");
            assert!(notes(&sb, "alice").is_empty() && notes(&sb, "bob").is_empty(), "{relevance}: nothing queued");
        }
    }
}

#[test]
fn names_a_change_near_lines_the_agent_changed_or_read_is_warned() {
    let sb = sandbox(None);
    let (alice, bob) = agents(&sb);
    // Lines 5 and 7: within three lines of each other.
    alice.edit("docs/guide.md", "Run make.", "Run make now.");
    bob.edit("docs/guide.md", "## Install", "## Installing");
    let a = poke(&alice);
    assert_match(&a, r"- \[medium\] docs/guide\.md: bob .* changed line 5 in their uncommitted work \(removes `#install`; adds `#installing`\)\. You changed line 7 of it\. \[ww\]");
    let ns = notes(&sb, "alice");
    assert_eq!(ns[0].kind, "ww");
    // A read of the changed lines: the reader is told.
    let sb = sandbox(None);
    let (alice, bob) = agents(&sb);
    alice.read("docs/guide.md");
    bob.edit("docs/guide.md", "Call the tool.", "Call the tool with --fast.");
    let a = poke(&alice);
    assert_match(&a, r"- \[medium\] docs/guide\.md: bob .* changed line 11 in their uncommitted work \(adds `--fast`\)\. You read lines 1–13 of it\. \[stale_read\]");
    assert_eq!(notes(&sb, "alice")[0].severity, "medium");
}

#[test]
fn names_symbol_keeps_bare_lines_for_a_file_without_a_parser_and_auto_is_the_default() {
    let sb = sandbox(None);
    let d = sb.json(&argv![cmd::POLICY, "show"], &sb.main);
    assert_eq!(d["warn"]["relevance"], "auto");
    let sb = sandbox(Some(json!({"warn": {"relevance": "symbol"}})));
    let (alice, bob) = agents(&sb);
    alice.read("docs/guide.md");
    bob.edit("docs/guide.md", "Call the tool.", "Call the tool with --fast.");
    let ns = notes(&sb, "alice");
    assert_eq!(ns[0].detail["precision"], "lines");
    assert_match(&ns[0].message, r"just changed L11, lines you read");
    assert!(!ns[0].delivered);
}

// ---------------------------------------------------------------- the envelope and the hunks

#[test]
fn envelope_a_warning_says_whose_work_its_state_the_order_and_where_it_stands_then_the_hunk_and_what_to_do() {
    let sb = sandbox(None);
    let (alice, bob) = agents(&sb);
    alice.edit("README.md", "See the guide.", "See the guide.\n\nInstall: [guide](docs/guide.md#install).");
    bob.edit("docs/guide.md", "## Install", "## Setup");
    let told = poke(&alice);
    assert_eq!(
        told,
        [
            "[mascc] 1 warning about parallel work in this repository:",
            "- [high] docs/guide.md: bob (workspace wt-b, branch b) changed line 5 in their uncommitted work (removes `#install`; adds `#setup`). Your README.md line 5 refers to `#install`. [stale_read]",
            "  Their work: uncommitted, still being worked on.",
            "  For you: It may concern you: a name matches, mascc did not check more.",
            "  Their change, docs/guide.md @@ -5,1 +5,1 @@:",
            "     Intro.",
            "     ",
            "    -## Install",
            "    +## Setup",
            "     ",
            "     Run make.",
            "  Do: account for their change before you change README.md line 5 again. See their change: `mascc diff --uncommitted docs/guide.md`.",
        ]
        .join("\n")
    );
    // A match by name never says that what the agent built is stale, in either order; the same lines changed by both say
    // that whoever integrates second resolves a conflict, and that the two changes overlap (nothing the agent built on
    // changed while theirs has not landed, and they do not simply combine).
    let sb = sandbox(None);
    let (alice, bob) = agents(&sb);
    bob.edit("docs/guide.md", "## Install", "## Setup");
    let told = alice.edit("README.md", "See the guide.", "See the guide.\n\nInstall: [guide](docs/guide.md#install).").context;
    assert_match(&told, r"\n  For you: It may concern you: a name matches, mascc did not check more\.");
    assert!(!told.contains("what you built is stale"), "{told}");
    let sb = sandbox(None);
    let (alice, bob) = agents(&sb);
    bob.edit("docs/guide.md", "Run make.", "Run make all.");
    let told = alice.edit("docs/guide.md", "Run make.", "Run make now.").context;
    assert_match(&told, r"You changed line 7 of it\. Whoever integrates second will have to resolve a conflict there; keep your change minimal, or coordinate\. \[ww\]");
    assert_match(&told, r"\n  For you: Your change to docs/guide\.md line 7 and theirs overlap: they conflict when the second of you lands\.");
    assert!(!told.contains("will be combined"), "{told}");
    assert!(!told.contains("stale"), "{told}");
    // A task name and a commit of their own are in the envelope; a read says the agent's copy does not have it.
    let sb = sandbox(None);
    let alice = ClaudeAgent::new(&sb, "alice", sb.wt("a")).env(env::AGENT, "alice");
    let bob = ClaudeAgent::new(&sb, "bob", sb.wt("b")).env(env::AGENT, "bob").env(env::TASK, "docs-rename");
    alice.start();
    bob.start();
    alice.read("docs/guide.md");
    bob.edit("docs/guide.md", "Call the tool.", "Call the tool with --fast.");
    bob.commit("Document the fast flag");
    let told = poke(&alice);
    assert_match(&told, "\n  Their work: task \"docs-rename\"; last commit \"Document the fast flag\"; committed, still being worked on\\.\n");
    assert_match(&told, r"\n  For you: What you read in docs/guide\.md lines 1–13 does not have their change: they have not landed it\.");
}

#[test]
fn envelope_main_now_has_says_what_to_update_for_the_kind_of_file() {
    let sb = Sandbox::with(RepoOptions::new().files(&files()).env(env::SYNC, "advise"));
    let (alice, bob) = agents(&sb);
    alice.read("docs/guide.md");
    alice.edit("README.md", "See the guide.", "See the guide.\n\nInstall: [guide](docs/guide.md#install).");
    bob.edit("docs/guide.md", "## Install", "## Setup");
    assert_match(&poke(&alice), r"refers to `#install`");
    bob.commit("Rename the install section");
    git(&sb.main, &["merge", "-q", "--no-edit", "b"]);
    let r = sb.mascc(&argv![cmd::CHECK, "--all", "--warn"], &sb.main);
    assert_ne!(r.code, 2, "{}", r.stderr);
    let told = poke(&alice);
    assert_match(&told, r"main now has bob's change to docs/guide\.md.*Bring main into your workspace \(`git merge --autostash main`\) and update your links and references\.");
    assert!(!told.contains("update your calls"), "{told}");
}

// The recorded case (sig2-mixed-claude): a landing of a settings key, its pages and a helper that reads it said
// "update your calls and references" to an agent whose work only names the setting. What to update follows the
// files its work is told about, not every file of the landing (the helper it only read is listed, not updated).
#[test]
fn envelope_main_now_has_a_setting_and_a_helper_it_only_read_says_uses_of_those_settings() {
    let sb = Sandbox::with(RepoOptions::new().files(&files()).env(env::SYNC, "advise"));
    let (alice, bob) = agents(&sb);
    alice.read("config.yaml");
    alice.read("app.py");
    alice.edit("README.md", "See the guide.", "See the guide.\n\nThe database port is `port` in config.yaml.");
    bob.edit("config.yaml", "port: 5432", "db_port: 5432");
    bob.edit("app.py", "cfg[\"port\"]", "cfg[\"db_port\"]");
    poke(&alice);
    bob.commit("Rename the port setting");
    git(&sb.main, &["merge", "-q", "--no-edit", "b"]);
    let r = sb.mascc(&argv![cmd::CHECK, "--all", "--warn"], &sb.main);
    assert_ne!(r.code, 2, "{}", r.stderr);
    let told = poke(&alice);
    assert_match(&told, r"main now has bob's change to config\.yaml.*and update your uses of those settings\.");
    assert!(!told.contains("update your calls"), "{told}");
}

// ---------------------------------------------------------------- delivery levels, subscriptions

fn held(sb: &Sandbox, ws: &str) -> String {
    let r = sb.mascc(&argv![cmd::STATUS, "--warnings", "--verbose"], sb.wt(ws));
    assert_eq!(r.code, 0, "{}", r.stderr);
    r.stdout
}

/// `status --warnings` as an agent reads it: a verdict first, then one line per warning under the other work, and
/// silent ones left out (counted); --verbose has them in full.
#[test]
fn status_warnings_a_verdict_first_grouped_by_the_other_work_silent_ones_counted_only() {
    let sb = sandbox(Some(json!({"signals": {"delivery": {"stale_read": "digest", "ww": "silent"}}})));
    let (alice, bob) = agents(&sb);
    alice.read("docs/guide.md");
    bob.edit("docs/guide.md", "Call the tool.", "Call the tool with --fast.");
    let r = sb.mascc(&argv![cmd::STATUS, "--warnings"], sb.wt("a"));
    assert_eq!(r.code, 0, "{}", r.stderr);
    assert_match(&r.stdout, r"^Nothing blocks your landing; 1 warning from 1 other work\.

wt-b \(branch b\):
  \[medium\] docs/guide\.md: bob .* \[stale_read\]

Their changes: `mascc diff --from b`\.
$");
    assert!(!r.stdout.contains("(digest)") && !r.stdout.contains("Their work:"), "{}", r.stdout);
    assert_eq!(sb.mascc(&argv![cmd::STATUS, "--warnings"], sb.wt("a")).stdout, "No warnings held for this workspace.\n", "delivered by the request");
}

/// A high warning about another work's uncommitted change blocks nothing now: the verdict says so, and that whoever
/// lands second has to resolve it (not a bare "Nothing blocks" beside a `[high]` line).
#[test]
fn status_warnings_a_high_overlap_with_unlanded_work_is_said_in_the_verdict() {
    let sb = sandbox(Some(json!({"signals": {"delivery": {"ww": "digest"}}})));
    let (alice, bob) = agents(&sb);
    alice.edit("docs/guide.md", "Call the tool.", "Call the tool twice.");
    bob.edit("docs/guide.md", "Call the tool.", "Call the tool with --fast.");
    let r = sb.mascc(&argv![cmd::STATUS, "--warnings"], sb.wt("a"));
    assert_eq!(r.code, 0, "{}", r.stderr);
    assert_match(&r.stdout, r"^Nothing blocks your landing yet; 1 high-severity warning from 1 other work: whoever of you lands second will have to resolve it\.

wt-b \(branch b\):
  \[high\] docs/guide\.md: bob .* \[ww\]
");
}

#[test]
fn delivery_interrupt_is_today_digest_waits_for_a_boundary_silent_is_only_recorded() {
    // interrupt (the default before the tiers, as this sandbox delivers: MASCC_TEST_TIERS=off): at the next tool call.
    let sb = sandbox(None);
    let (alice, bob) = agents(&sb);
    alice.read("docs/guide.md");
    bob.edit("docs/guide.md", "Call the tool.", "Call the tool with --fast.");
    assert_eq!(warning_items(&poke(&alice)).len(), 1);
    // digest: not at the next tool call; at the agent's next boundary (a commit), with the others held.
    let sb = sandbox(Some(json!({"signals": {"delivery": {"stale_read": "digest"}}})));
    let (alice, bob) = agents(&sb);
    alice.read("docs/guide.md");
    bob.edit("docs/guide.md", "Call the tool.", "Call the tool with --fast.");
    assert_eq!(poke(&alice), "");
    assert_eq!(poke(&alice), "", "still held");
    alice.edit("README.md", "# demo", "# Demo");
    let at_commit = alice.commit("Capitalize the title").context;
    assert_match(&at_commit, r"- \[medium\] docs/guide\.md: bob .* \(adds `--fast`\)\. You read lines 1–13 of it\. \[stale_read\]");
    assert!(notes(&sb, "alice").iter().all(|n| n.delivered));
    // On request: `mascc status --warnings` delivers what is held.
    let sb = sandbox(Some(json!({"signals": {"delivery": {"stale_read": "digest"}}})));
    let (alice, bob) = agents(&sb);
    alice.read("docs/guide.md");
    bob.edit("docs/guide.md", "Call the tool.", "Call the tool with --fast.");
    let shown = held(&sb, "a");
    assert_match(&shown, r"^\(digest\) - \[medium\] docs/guide\.md: bob .* \[stale_read\]\n  Their work: ");
    assert_eq!(poke(&alice), "");
    assert_eq!(held(&sb, "a"), "No warnings held for this workspace.\n", "delivered by the request");
    // silent: never in the agent's context; recorded, shown by status, and still there afterwards.
    let sb = sandbox(Some(json!({"signals": {"delivery": {"stale_read": "silent"}}})));
    let (alice, bob) = agents(&sb);
    alice.read("docs/guide.md");
    bob.edit("docs/guide.md", "Call the tool.", "Call the tool with --fast.");
    assert_eq!(poke(&alice), "");
    alice.edit("README.md", "# demo", "# Demo");
    assert!(warning_items(&alice.commit("Capitalize").context).is_empty());
    assert_match(&held(&sb, "a"), r"^\(silent\) - \[medium\] docs/guide\.md: bob");
    assert_match(&held(&sb, "a"), r"^\(silent\) ");
    assert!(notes(&sb, "alice").iter().all(|n| !n.delivered));
    // The landing check is not changed by any of it (tests/signals.rs only judges delivery).
    let d = sb.json(&argv![cmd::POLICY, "show"], &sb.main);
    assert_eq!(d["signals"]["delivery"]["stale_read"], "silent");
    assert_eq!(d["signals"]["delivery"]["ww"], "tier", "the tiers decide (tests/tiers.rs)");
    assert_eq!(d["signals"]["budget"], 12);
}

// The ceiling on interruptions (`signals.budget`) is in tests/tiers.rs.

#[test]
fn subscriptions_a_task_or_agent_hears_about_paths_and_names_it_subscribed_to_and_kinds_it_raised() {
    let sb = sandbox(Some(json!({"signals": {"subscriptions": [
        {"agent": "alice", "paths": ["docs/"]},
        {"agent": "carol", "names": ["fast"]}
    ]}})));
    let (alice, bob) = agents(&sb);
    alice.read("README.md");
    bob.edit("docs/guide.md", "## Usage", "## Using it");
    let told = poke(&alice);
    assert_match(&told, r"- \[low\] docs/guide\.md: bob \(workspace wt-b, branch b\) changed line 9 in their uncommitted work\. You subscribed to the path `docs/` \(signals\.subscriptions\)\.\n");
    assert_match(&told, r"\n  Their change, docs/guide\.md @@ -9,1 \+9,1 @@:\n");
    assert_eq!(notes(&sb, "alice")[0].kind, "subscription");
    // A name: carol hears of a change whose words have it.
    let carol = ClaudeAgent::new(&sb, "carol", sb.add_workspace("c")).env(env::AGENT, "carol");
    carol.start();
    carol.read("README.md");
    bob.edit("docs/guide.md", "Call the tool.", "Call the tool with --fast.");
    assert_match(&poke(&carol), r"You subscribed to the name `fast`");
    // A kind: a subscription raises a digest kind to interrupt for the task or agent it names.
    let sb = sandbox(Some(json!({"signals": {"delivery": {"stale_read": "digest"}, "subscriptions": [{"agent": "alice", "kinds": ["stale_read"]}]}})));
    let (alice, bob) = agents(&sb);
    let carol = ClaudeAgent::new(&sb, "carol", sb.add_workspace("c")).env(env::AGENT, "carol");
    carol.start();
    alice.read("docs/guide.md");
    carol.read("docs/guide.md");
    bob.edit("docs/guide.md", "Call the tool.", "Call the tool with --fast.");
    assert_eq!(warning_items(&poke(&alice)).len(), 1, "alice subscribed to the kind: at once");
    assert_eq!(poke(&carol), "", "carol's waits for a boundary");
}
