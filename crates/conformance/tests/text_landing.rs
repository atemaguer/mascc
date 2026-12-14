//! The landing check on text files without a parser (spec/findings.md "Stale reads of other text
//! files" and "write_skew on text files"): a stale read of such a file blocks only when the work's own change refers to
//! a name the target's change removed or renamed and the work has not brought that change in; a merge of main that
//! contains the change clears it for the lines written after it; everything else is reported at warn. And the outgoing
//! direction: the work removes or renames a heading or a key that lines added on the target since its base refer to.
//!
//! The shape of the recorded text sweeps: a feature adds a section that links to an
//! area's section and names its setting; a disruptor renames the section's heading (or a key) and updates the existing
//! references. 77 of 111 rejections there would have passed: the feature had merged main and fixed its links.

use mascc_conformance::anomaly_kit::local_policy;
use mascc_conformance::anomaly_kit::land_ok;
use mascc_conformance::scenario::{check, land, NO_ARGS};
use mascc_conformance::*;
use serde_json::json;

const PAGE: &str = "# Caching\n\nResponses are cached.\n\n## Cache expiry\n\nCached entries expire after the number of seconds in `cache.ttl_seconds`.\n\n## Warming the cache\n\nWarm it after a deploy.\n";
const GUIDE: &str = "# Caching guide 1\n\nThis guide depends on when cached entries expire, described in [Cache expiry](../cache.md#cache-expiry), set by `cache.ttl_seconds`.\n\n## Steps\n\n1. Read the overview.\n";
const CONFIG: &str = "{\n  \"backend\": \"memory\",\n  \"ttl_seconds\": 300,\n  \"enabled\": true\n}\n";
const SECTION: &str = "\n## Feature 1\n\nEntries expire as described in [Cache expiry](../cache.md#cache-expiry); see `cache.ttl_seconds`.\n";

fn files() -> Vec<(&'static str, &'static str)> {
    vec![("docs/cache.md", PAGE), ("docs/guides/cache-1.md", GUIDE), ("config/cache.json", CONFIG), ("README.md", "# demo\n")]
}

/// The recorded sweeps' landing check: read-committed (`--reads read-committed`, as every live run), or the default.
fn sandbox(reads: Option<&str>) -> Sandbox {
    let sb = Sandbox::with(RepoOptions::new().files(&files()).env(env::SYNC, "advise"));
    if let Some(r) = reads {
        local_policy(&sb, &json!({"landing": {"reads": r}}));
    }
    sb
}

fn agents(sb: &Sandbox) -> (ClaudeAgent<'_>, ClaudeAgent<'_>) {
    let feature = ClaudeAgent::new(sb, "alice", sb.wt("a")).env(env::AGENT, "alice");
    let disruptor = ClaudeAgent::new(sb, "bob", sb.wt("b")).env(env::AGENT, "bob");
    feature.start();
    disruptor.start();
    (feature, disruptor)
}

/// The disruptor renames the section's heading and updates the existing link, and lands.
fn rename_heading_and_land(sb: &Sandbox, bob: &ClaudeAgent) {
    bob.read("docs/cache.md");
    bob.edit("docs/cache.md", "## Cache expiry", "## Expiring entries");
    bob.edit("docs/guides/cache-1.md", "(../cache.md#cache-expiry)", "(../cache.md#expiring-entries)");
    bob.commit("Rename the expiry section");
    land_ok(sb, sb.wt("b"), NO_ARGS);
}

/// The feature reads the page and its guide, and adds its section (a link to the section as it is now).
fn add_section(alice: &ClaudeAgent) {
    alice.read("docs/cache.md");
    alice.read("docs/guides/cache-1.md");
    alice.edit("docs/guides/cache-1.md", "1. Read the overview.", &format!("1. Read the overview.\n{SECTION}"));
}

/// The feature brings main in with a tool call (as the agents of the sweeps did, or the automatic sync).
fn merge_main(sb: &Sandbox, alice: &ClaudeAgent) {
    alice.bash("git merge --autostash --no-edit main", || {
        git(sb.wt("a"), &["merge", "-q", "--autostash", "--no-edit", "main"]);
        String::new()
    });
}

fn blocking_kinds(r: &scenario::LandResult) -> Vec<(String, String, String)> {
    r.blocking.iter().map(|f| (f["kind"].as_str().unwrap_or("").to_string(), f["path"].as_str().unwrap_or("").to_string(), f["message"].as_str().unwrap_or("").to_string())).collect()
}

// ---------------------------------------------------------------- stale reads

// The recorded case (sig-text-claude, names, seed 1, tasks t0 and t1): the feature merged main and fixed its links,
// three attempts were rejected for "you read L1-11 at … (before a sync); main has since changed L5", and each would
// have passed.
#[test]
fn a_feature_that_merged_main_and_fixed_its_links_lands() {
    for reads in [Some("read-committed"), None] {
        let sb = sandbox(reads);
        let (alice, bob) = agents(&sb);
        add_section(&alice);
        rename_heading_and_land(&sb, &bob);
        merge_main(&sb, &alice);
        alice.edit("docs/guides/cache-1.md", "described in [Cache expiry](../cache.md#cache-expiry); see", "described in [Expiring entries](../cache.md#expiring-entries); see");
        alice.commit("Feature 1");
        let r = land(&sb, sb.wt("a"), NO_ARGS);
        assert_eq!(r.result, land::LANDED, "{reads:?}: {:?}", blocking_kinds(&r));
    }
}

#[test]
fn a_feature_that_merged_main_but_still_links_to_the_old_heading_is_rejected() {
    for reads in [Some("read-committed"), None] {
        let sb = sandbox(reads);
        let (alice, bob) = agents(&sb);
        add_section(&alice);
        rename_heading_and_land(&sb, &bob);
        merge_main(&sb, &alice);
        alice.commit("Feature 1");
        let r = land(&sb, sb.wt("a"), NO_ARGS);
        assert_ne!(r.result, land::LANDED, "{reads:?}");
        let b = blocking_kinds(&r);
        assert!(
            b.iter().any(|(k, p, m)| k == "stale_read" && p == "docs/cache.md" && m.contains("your change refers to `#cache-expiry` (docs/guides/cache-1.md:")),
            "{reads:?}: {b:?}"
        );
    }
}

#[test]
fn a_feature_that_never_merged_and_links_to_the_old_heading_is_rejected() {
    for reads in [Some("read-committed"), None] {
        let sb = sandbox(reads);
        let (alice, bob) = agents(&sb);
        add_section(&alice);
        alice.commit("Feature 1");
        rename_heading_and_land(&sb, &bob);
        let r = land(&sb, sb.wt("a"), NO_ARGS);
        assert_ne!(r.result, land::LANDED, "{reads:?}");
        let b = blocking_kinds(&r);
        assert!(b.iter().any(|(k, p, m)| k == "stale_read" && p == "docs/cache.md" && m.contains("which main removed or renamed")), "{reads:?}: {b:?}");
    }
}

#[test]
fn a_read_page_whose_change_the_work_does_not_refer_to_is_reported_at_warn() {
    for reads in [Some("read-committed"), None] {
        let sb = sandbox(reads);
        let (alice, bob) = agents(&sb);
        alice.read("docs/cache.md");
        alice.edit("README.md", "# demo", "# demo\n\nA small cache.");
        alice.commit("Readme");
        rename_heading_and_land(&sb, &bob);
        let f = check(&sb, sb.wt("a"), NO_ARGS);
        let s = f.iter().find(|f| f["kind"] == "stale_read" && f["path"] == "docs/cache.md").unwrap_or_else(|| panic!("{reads:?}: reported: {f:?}"));
        assert_eq!(s["severity"], "medium", "{s}");
        assert!(s["message"].as_str().unwrap().contains("your change does not refer to a name that changed"), "{s}");
        let r = land(&sb, sb.wt("a"), NO_ARGS);
        assert_eq!(r.result, land::LANDED, "{reads:?}: {:?}", blocking_kinds(&r));
        assert_eq!(r.raw["results"][0]["belowThreshold"], 1, "reported, not blocking");
    }
}

#[test]
fn a_setting_renamed_on_main_blocks_a_feature_that_still_names_it() {
    let sb = sandbox(Some("read-committed"));
    let (alice, bob) = agents(&sb);
    alice.read("config/cache.json");
    alice.edit("README.md", "# demo", "# demo\n\nEntries expire after `cache.ttl_seconds` seconds.");
    alice.commit("Readme");
    bob.read("config/cache.json");
    bob.edit("config/cache.json", "\"ttl_seconds\": 300", "\"expiry_seconds\": 300");
    bob.edit("docs/cache.md", "`cache.ttl_seconds`", "`cache.expiry_seconds`");
    bob.commit("Rename the setting");
    land_ok(&sb, sb.wt("b"), NO_ARGS);
    let r = land(&sb, sb.wt("a"), NO_ARGS);
    assert_ne!(r.result, land::LANDED);
    let b = blocking_kinds(&r);
    assert!(b.iter().any(|(k, p, m)| k == "stale_read" && p == "config/cache.json" && m.contains("your change refers to `ttl_seconds` (README.md:3)")), "{b:?}");
}

// The rule for parsed code is unchanged: tests/stale_reads.rs and tests/isolation.rs pass as they were.

// ---------------------------------------------------------------- write_skew, outgoing

// The 13 broken landings of the recorded sweeps: the feature lands first with its new link; the disruptor, from a base
// before it, renames the heading, updates the links it knew of, and lands.
#[test]
fn a_rename_that_breaks_links_main_added_since_its_base_is_rejected() {
    for reads in [Some("read-committed"), None] {
        let sb = sandbox(reads);
        let (alice, bob) = agents(&sb);
        bob.read("docs/cache.md");
        bob.edit("docs/cache.md", "## Cache expiry", "## Expiring entries");
        bob.edit("docs/guides/cache-1.md", "(../cache.md#cache-expiry), set by", "(../cache.md#expiring-entries), set by");
        bob.commit("Rename the expiry section");
        add_section(&alice);
        alice.commit("Feature 1");
        land_ok(&sb, sb.wt("a"), NO_ARGS);
        let r = land(&sb, sb.wt("b"), NO_ARGS);
        assert_ne!(r.result, land::LANDED, "{reads:?}");
        let f = r.blocking.iter().find(|f| f["kind"] == "write_skew" && f["direction"] == "outgoing").unwrap_or_else(|| panic!("{reads:?}: {:?}", blocking_kinds(&r)));
        assert_eq!(f["path"], "docs/cache.md");
        assert_eq!(f["precision"], "names");
        assert_eq!(
            f["message"],
            "docs/cache.md: main has a reference to `#cache-expiry` that your change breaks (you removed or renamed it): docs/guides/cache-1.md:11. Update that reference in your work, or keep `#cache-expiry`"
        );
        assert_eq!(f["callers"][0]["text"], "Entries expire as described in [Cache expiry](../cache.md#cache-expiry); see `cache.ttl_seconds`.");
        assert!(r.reason.as_deref().unwrap_or("").contains("your change breaks links and references on main"), "{:?}", r.reason);
        // Merging main and updating the new link too: it lands.
        merge_into(&sb, &bob, "b");
        bob.edit("docs/guides/cache-1.md", "[Cache expiry](../cache.md#cache-expiry); see", "[Expiring entries](../cache.md#expiring-entries); see");
        bob.commit("Update the new link");
        let r = land(&sb, sb.wt("b"), NO_ARGS);
        assert_eq!(r.result, land::LANDED, "{reads:?}: {:?}", blocking_kinds(&r));
    }
}

#[test]
fn a_setting_renamed_after_a_page_that_names_it_landed_is_rejected() {
    let sb = sandbox(Some("read-committed"));
    let (alice, bob) = agents(&sb);
    bob.read("config/cache.json");
    bob.edit("config/cache.json", "\"ttl_seconds\": 300", "\"expiry_seconds\": 300");
    bob.edit("docs/cache.md", "`cache.ttl_seconds`", "`cache.expiry_seconds`");
    bob.edit("docs/guides/cache-1.md", "set by `cache.ttl_seconds`", "set by `cache.expiry_seconds`");
    bob.commit("Rename the setting");
    alice.edit("README.md", "# demo", "# demo\n\nEntries expire after `cache.ttl_seconds` seconds.");
    alice.commit("Readme");
    land_ok(&sb, sb.wt("a"), NO_ARGS);
    let r = land(&sb, sb.wt("b"), NO_ARGS);
    assert_ne!(r.result, land::LANDED);
    let b = blocking_kinds(&r);
    assert!(b.iter().any(|(k, p, m)| k == "write_skew" && p == "config/cache.json" && m.contains("main has a reference to `ttl_seconds` that your change breaks") && m.contains("README.md:3")), "{b:?}");
}

#[test]
fn a_rename_whose_old_name_main_does_not_use_lands() {
    let sb = sandbox(Some("read-committed"));
    let (alice, bob) = agents(&sb);
    bob.edit("docs/cache.md", "## Warming the cache", "## Cache warming");
    bob.commit("Rename the warming section");
    add_section(&alice);
    alice.commit("Feature 1");
    land_ok(&sb, sb.wt("a"), NO_ARGS);
    let r = land(&sb, sb.wt("b"), NO_ARGS);
    assert_eq!(r.result, land::LANDED, "{:?}", blocking_kinds(&r));
}

/// Merge main into a workspace with a tool call.
fn merge_into(sb: &Sandbox, agent: &ClaudeAgent, ws: &str) {
    agent.bash("git merge --autostash --no-edit main", || {
        git(sb.wt(ws), &["merge", "-q", "--autostash", "--no-edit", "main"]);
        String::new()
    });
}

// ---------------------------------------------------------------- told of the change before it landed

const BACKUPS: &str = "{\n  \"enabled\": true,\n  \"retention_days\": 7,\n  \"dir\": \"/var/backups\"\n}\n";
const NESTED: &str = "{\n  \"enabled\": true,\n  \"retention\": {\n    \"days\": 7\n  },\n  \"dir\": \"/var/backups\"\n}\n";
const CONFIG_PY: &str = "\"\"\"Settings: config.get(\"backups.retention_days\").\"\"\"\nimport json\n\n\ndef get(path):\n    return json.loads(path)\n";
const M3: &str = "# module m3\nfrom tools import config\n\n\ndef f3_0(x):\n    return config.get(\"backups.retention_days\") + x + 3\n\n\ndef f3_1(x):\n    return x + 1\n";
const M4: &str = "# module m4\nfrom tools import config\n\n\ndef f4_0(x):\n    return config.get(\"backups.retention_days\") + x + 4\n\n\ndef f4_1(x):\n    return x + 1\n";

fn mixed_sandbox(relevance: &str) -> Sandbox {
    let sb = Sandbox::with(
        RepoOptions::new()
            .files(&[("config/backups.json", BACKUPS), ("tools/config.py", CONFIG_PY), ("pkg/m3.py", M3), ("pkg/m4.py", M4), ("README.md", "# demo\n")])
            .env(env::SYNC, "advise"),
    );
    local_policy(&sb, &json!({"landing": {"reads": "read-committed"}, "warn": {"relevance": relevance}}));
    sb
}

/// A call that reads nothing of interest: it takes the next delivery.
fn poke(a: &ClaudeAgent) -> String {
    a.call("Glob", json!({"pattern": "*.none"}), || json!({"filenames": [], "durationMs": 1, "numFiles": 0, "truncated": false})).pre.context
}

// The recorded misses (sig2-mixed-claude, seed 1, lines and names, t2 and t0): the feature read the settings file,
// was warned of the disruptor's uncommitted move of the key into a nested object, kept the key that main still had
// (as it should, then), and finished; the disruptor landed; the feature's landing let the old key through.
#[test]
fn a_feature_told_of_a_moved_key_before_it_landed_and_still_naming_it_is_rejected() {
    for relevance in ["lines", "names", "auto"] {
        for told_first in [true, false] {
            let sb = mixed_sandbox(relevance);
            let (alice, bob) = agents(&sb);
            let disrupt = || {
                bob.read("config/backups.json");
                bob.write("config/backups.json", NESTED);
                bob.edit("tools/config.py", "backups.retention_days", "backups.retention.days");
                bob.edit("pkg/m3.py", "backups.retention_days\") + x + 3", "backups.retention.days\") + x + 3");
                bob.edit("pkg/m4.py", "backups.retention_days\") + x + 4", "backups.retention.days\") + x + 4");
            };
            // As recorded: the disruptor's write came first, and the warning reached the feature before its first line.
            if told_first {
                disrupt();
            }
            alice.read("config/backups.json");
            alice.read("tools/config.py");
            let mut told = poke(&alice);
            alice.edit("pkg/m3.py", "    return x + 1\n", "    return x + 1\n\n\ndef feat2_3(x):\n    return config.get(\"backups.retention_days\") + x\n");
            if !told_first {
                disrupt();
                told = poke(&alice);
            }
            alice.edit("pkg/m4.py", "    return x + 1\n", "    return x + 1\n\n\ndef feat2_4(x):\n    return config.get(\"backups.retention_days\") + x\n");
            alice.commit("Feature backups");
            bob.commit("Nest the retention key");
            land_ok(&sb, sb.wt("b"), NO_ARGS);
            let r = land(&sb, sb.wt("a"), NO_ARGS);
            assert_ne!(r.result, land::LANDED, "{relevance} told first {told_first}: told {told:?}");
            let b = blocking_kinds(&r);
            assert!(
                b.iter().any(|(k, p, m)| k == "stale_read" && p == "config/backups.json" && m.contains("your change refers to `retention_days`")),
                "{relevance} told first {told_first}: {b:?}"
            );
        }
    }
}

// The feature read the page, merged main, read main's version again, and still links to the old heading: the message
// says it read main's current version (not "main changed it since that version"), and that re-reading does not clear
// it, only the link does.
#[test]
fn a_re_read_after_the_merge_is_named_and_the_advice_is_to_change_the_line() {
    let sb = sandbox(None);
    let (alice, bob) = agents(&sb);
    add_section(&alice);
    rename_heading_and_land(&sb, &bob);
    merge_main(&sb, &alice);
    alice.read("docs/cache.md");
    alice.commit("Feature 1");
    let r = land(&sb, sb.wt("a"), NO_ARGS);
    assert_ne!(r.result, land::LANDED);
    let b = blocking_kinds(&r);
    let (_, _, m) = b.iter().find(|(k, p, _)| k == "stale_read" && p == "docs/cache.md").unwrap_or_else(|| panic!("{b:?}"));
    assert!(m.contains("and main's current one since") && !m.contains("since that version"), "{m}");
    assert!(m.contains("your change refers to `#cache-expiry` (docs/guides/cache-1.md:") && m.contains("re-reading the file does not clear this"), "{m}");
}

// Seen in use: removing the `e2b` dependency from a package.json was rejected for "57 references to
// `dependencies.e2b` that your change breaks", all of them the word e2b in Markdown that main had added. A removed
// setting or dependency is broken only where something reads it: code that imports it, configuration that names it.
#[test]
fn a_removed_dependency_is_not_broken_by_prose_that_mentions_it_only_by_code_that_imports_it() {
    let pkg = "{\n  \"name\": \"web\",\n  \"dependencies\": {\n    \"e2b\": \"^1.0.0\",\n    \"zod\": \"^3.0.0\"\n  }\n}\n";
    for importer in [false, true] {
        let sb = Sandbox::with(RepoOptions::new().files(&[("apps/web/package.json", pkg), ("README.md", "# demo\n")]).env(env::SYNC, "advise"));
        let (alice, bob) = agents(&sb);
        alice.write("docs/runtime-api.md", "# Runtime API\n\nThe runtime runs in an e2b sandbox. Set up e2b first (`e2b auth`).\n");
        if importer {
            alice.write("apps/web/src/run.ts", "import { Sandbox } from 'e2b';\n\nexport const s = Sandbox;\n");
        }
        alice.commit("docs");
        land_ok(&sb, sb.wt("a"), NO_ARGS);
        bob.edit("apps/web/package.json", "    \"e2b\": \"^1.0.0\",\n", "");
        bob.commit("Drop e2b");
        let r = land(&sb, sb.wt("b"), NO_ARGS);
        if importer {
            assert_ne!(r.result, land::LANDED);
            let b = blocking_kinds(&r);
            assert!(b.iter().any(|(k, _, m)| k == "write_skew" && m.contains("apps/web/src/run.ts:1") && !m.contains("runtime-api.md")), "{b:?}");
        } else {
            assert_eq!(r.result, land::LANDED, "{:?}", blocking_kinds(&r));
        }
    }
}
