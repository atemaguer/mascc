//! The binary's dispatch: usage, unknown commands, and native help.

use std::process::Command;

/// Runs the binary in an empty directory outside any repository: every command is native now, so running `land` (or
/// anything that writes) from the crate dir would act on the workspace the tests run in (it once landed one).
fn mascc(args: &[&str]) -> (i32, String, String) {
    static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!("mascc-cli-test-{}-{}", std::process::id(), N.fetch_add(1, std::sync::atomic::Ordering::SeqCst)));
    std::fs::create_dir_all(&dir).unwrap();
    let o = Command::new(env!("CARGO_BIN_EXE_mascc")).args(args).current_dir(&dir).env("GIT_CEILING_DIRECTORIES", std::env::temp_dir()).env("NO_COLOR", "1").output().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    (o.status.code().unwrap_or(-1), String::from_utf8_lossy(&o.stdout).into(), String::from_utf8_lossy(&o.stderr).into())
}

#[test]
fn usage() {
    let want = include_str!("../help/_usage.txt");
    assert_eq!(mascc(&["--help"]), (0, want.to_string(), String::new()));
    assert_eq!(mascc(&["help"]).0, 0);
    assert_eq!(mascc(&[]), (1, want.to_string(), String::new()));
}

#[test]
fn unknown_commands() {
    let (code, out, err) = mascc(&["nope"]);
    assert_eq!((code, out.as_str()), (1, ""));
    assert_eq!(err, format!("mascc: unknown command 'nope'\n\n{}", include_str!("../help/_usage.txt")));
}

#[test]
fn command_help() {
    let (code, out, _) = mascc(&["land", "--help"]);
    assert_eq!(code, 0);
    assert!(out.starts_with("usage: mascc land"));
}

#[test]
fn hook_help_describes_stdin_and_an_empty_event_stays_silent() {
    for flag in ["-h", "--help"] {
        let (code, out, err) = mascc(&["hook", flag]);
        assert_eq!((code, err), (0, String::new()));
        assert!(out.starts_with("usage: mascc hook") && out.contains("--agent") && out.contains("stdin"));
    }
    assert!(mascc(&["hook", "--help"]).1.contains("mascc hook --agent generic"));
    assert_eq!(mascc(&["hook"]), (0, String::new(), String::new()));
}

#[test]
fn bad_options_print_usage() {
    let (code, _, err) = mascc(&["sessions", "--bogus"]);
    assert_eq!(code, 1);
    assert!(err.starts_with("mascc sessions: Unknown option '--bogus'\n\nusage: mascc sessions"));
}

fn version_json() -> serde_json::Value {
    let (code, out, err) = mascc(&["version", "--json"]);
    assert_eq!(code, 0, "{err}");
    serde_json::from_str(&out).unwrap()
}

#[test]
fn version_json_has_exactly_its_keys_and_names_this_build() {
    let v = version_json();
    let keys: Vec<&str> = v.as_object().unwrap().keys().map(String::as_str).collect();
    assert_eq!(keys, ["version", "commit", "built", "target", "store_schema", "log_format", "min_git", "git", "features"]);
    let git: Vec<&str> = v["git"].as_object().unwrap().keys().map(String::as_str).collect();
    assert_eq!(git, ["found", "version", "ok"]);
    assert_eq!(v["version"], env!("CARGO_PKG_VERSION"));
    let (_, short, _) = mascc(&["--version"]);
    assert_eq!(short, format!("mascc {} ({})\n", v["version"].as_str().unwrap(), v["commit"].as_str().unwrap()));
    assert!(!v["target"].as_str().unwrap().is_empty());
    assert_eq!(v["min_git"], "2.38");
    assert_eq!(v["log_format"], "mascc-log/1");
    assert!(v["store_schema"].as_i64().unwrap() > 0);
    let (code, text, _) = mascc(&["version"]);
    assert_eq!(code, 0);
    assert!(text.starts_with(&short), "{text}");
    let (code, _, err) = mascc(&["version", "--bogus"]);
    assert_eq!(code, 1);
    assert!(err.starts_with("mascc version: Unknown option '--bogus'\n\nusage: mascc version"), "{err}");
}

/// For each feature name, how this binary shows it has the capability: a command's help that names it. A feature in
/// `mascc version --json` without a probe here, or a probe that fails, fails the test; so does a name the docs lack.
const PROBES: &[(&str, &[&str], &str)] = &[
    ("attach-no-dir", &["workspace", "--help"], "attach (<dir> | --no-dir [--root <path>])"),
    ("board", &["board", "--help"], "post <channel>"),
    ("board-postgres", &["board", "--help"], "--database <postgres://...>"),
    ("board-tasks", &["task", "--help"], "claim <task>"),
    ("board-tcp", &["board", "--help"], "--listen <host:port>"),
    ("content-policy", &["sync", "--help"], "--content <c>"),
    ("events", &["events", "--help"], "usage: mascc events"),
    ("findings", &["findings", "--help"], "--since <cursor>"),
    ("findings-hosts", &["findings", "--help"], "--hosts"),
    ("land-record", &["land", "--help"], "--record <commit> --task <key>"),
    ("land-record-unknown-commit", &["land", "--help"], "not here yet"),
    ("shared-store", &["setup", "--help"], "MASCC_STORE=<dir>"),
    ("state", &["state", "--help"], "usage: mascc state"),
    ("sync", &["sync", "--help"], "mascc sync --once"),
    ("sync-adopt", &["sync", "--help"], "mascc sync adopt --force"),
    ("sync-have", &["sync", "--help"], "--have <commits>"),
    ("sync-refs-in", &["sync", "--help"], "--refs-out <dir>"),
    ("sync-refs-in-git-dir", &["sync", "--help"], "--refs-in <bundle|dir|git dir>"),
    ("sync-remote-id", &["sync", "--help"], "mascc sync remote-id <url>"),
    ("task-handoff", &["workspace", "--help"], "mascc workspace release --task <key>"),
    ("workspace-hold", &["workspace", "--help"], "mascc workspace hold --task <key>"),
];

#[test]
fn version_features_are_exactly_what_this_binary_supports_sorted_and_documented() {
    let v = version_json();
    let features: Vec<String> = v["features"].as_array().unwrap().iter().map(|f| f.as_str().unwrap().to_string()).collect();
    let mut sorted = features.clone();
    sorted.sort();
    sorted.dedup();
    assert_eq!(features, sorted, "sorted, without repeats");
    // The build's cargo features decide which names it has.
    let want: Vec<&str> = PROBES
        .iter()
        .map(|(n, _, _)| *n)
        .filter(|n| if n.starts_with("board") { cfg!(feature = "board") && (*n != "board-postgres" || cfg!(feature = "postgres")) } else { cfg!(feature = "awareness") })
        .collect();
    assert_eq!(features, want, "mascc version --json's features vs PROBES (crates/cli/tests/cli.rs)");
    for (name, args, needle) in PROBES {
        if !features.iter().any(|f| f == name) {
            continue;
        }
        let (code, out, err) = mascc(args);
        assert_eq!(code, 0, "{name}: mascc {}: {err}", args.join(" "));
        assert!(out.contains(needle), "{name}: `mascc {}` does not mention {needle:?}", args.join(" "));
    }
    // docs/install.md's table of features names every one, each with the version that added it.
    let doc = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/install.md")).unwrap();
    let documented: Vec<&str> = doc
        .lines()
        .filter_map(|l| l.strip_prefix("| `"))
        .filter_map(|l| l.split_once("` |"))
        .filter(|(_, rest)| rest.trim_start().starts_with(|c: char| c.is_ascii_digit()))
        .map(|(n, _)| n)
        .collect();
    for (n, _, _) in PROBES {
        assert!(documented.contains(n), "docs/install.md's Features table lacks {n}");
    }
    for n in &documented {
        assert!(PROBES.iter().any(|(p, _, _)| p == n), "docs/install.md documents {n}, which no build has");
    }
}
