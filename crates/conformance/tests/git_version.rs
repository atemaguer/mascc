//! Conformance: the git mascc needs (spec/cli.md "Requirements"). With a git older than
//! 2.38, commands and `serve` refuse with an error naming the version needed, and the hook fails open, with one line
//! in errors.log and one notice to the agent. With 2.38 or 2.39 (no `merge-tree --merge-base`), the sync of a
//! workspace with uncommitted changes still merges, from commits on no ref.

use std::path::{Path, PathBuf};

use mascc_conformance::scenario::{commit_all, is_ancestor, land, AREA_SIG, FILES, NO_ARGS};
use mascc_conformance::*;
use serde_json::json;

/// The real git on the sandbox's PATH.
fn real_git() -> PathBuf {
    safe_path().split(':').map(|d| Path::new(d).join("git")).find(|p| p.is_file()).expect("git on PATH")
}

/// A `git` that says it is `version` and runs the real one for everything else; with `no_merge_base`, it refuses
/// `--merge-base=…` as git before 2.40 does. Put first on the sandbox's PATH.
fn fake_git(sb: &Sandbox, version: &str, no_merge_base: bool) {
    let dir = sb.home.join("old-git");
    std::fs::create_dir_all(&dir).unwrap();
    let refuse = if no_merge_base { "for a in \"$@\"; do case \"$a\" in --merge-base=*) echo 'usage: git merge-tree [--write-tree] <branch1> <branch2>' >&2; exit 129;; esac; done\n" } else { "" };
    let script = format!(
        "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo 'git version {version}'; exit 0; fi\n{refuse}exec '{}' \"$@\"\n",
        real_git().display()
    );
    let p = dir.join("git");
    std::fs::write(&p, script).unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    sb.set_env("PATH", format!("{}:{}", dir.display(), safe_path()));
}

#[test]
fn with_git_2_34_commands_and_serve_refuse_naming_the_version_needed() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES));
    fake_git(&sb, "2.34.1", true);
    for args in [vec!["status"], vec!["land", "--dry-run"], vec!["serve"], vec!["check", "--json"]] {
        let r = sb.mascc(&args, sb.wt("a"));
        assert_eq!(r.code, 1, "{args:?}: {r:?}");
        assert!(r.stderr.contains("mascc needs git 2.38 or newer") && r.stderr.contains("is 2.34.1"), "{args:?}: {}", r.stderr);
    }
    // Help is still shown, and where the store (and errors.log) is.
    assert_eq!(sb.mascc(&["land", "--help"], sb.wt("a")).code, 0);
    assert_eq!(sb.mascc(&["store", "path"], sb.wt("a")).code, 0);
    // A new enough git: the same command runs.
    fake_git(&sb, "2.38.0", false);
    assert_eq!(sb.mascc(&["status"], sb.wt("a")).code, 0);
}

#[test]
fn with_git_2_34_the_hook_fails_open_logs_once_and_tells_the_agent_once() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES));
    fake_git(&sb, "2.34.1", true);
    let alice = ClaudeAgent::new(&sb, "cc-alice", sb.wt("a"));
    let pre = alice.pre("Read", json!({ "file_path": sb.wt("a").join("README.md").to_string_lossy() }));
    assert!(pre.0.stdout.is_empty() && pre.0.code == 0, "PreToolUse fails open and says nothing: {:?}", pre.0);
    let post = alice.post(&pre.1, json!({}));
    assert_eq!(post.code, 0);
    assert!(post.context.contains("mascc is not running here: mascc needs git 2.38 or newer"), "told once: {:?}", post);
    assert!(post.context.contains("tell the user"), "{}", post.context);
    let again = alice.read("README.md");
    assert!(again.context.is_empty(), "not told again: {}", again.context);
    assert!(alice.event("UserPromptSubmit", json!({ "prompt": "go on" })).context.is_empty());
    let log = sb.errors_log().unwrap_or_default();
    assert_eq!(log.matches("mascc needs git 2.38 or newer").count(), 1, "logged once: {log}");
    assert!(sb.sql("SELECT id FROM txn", &[]).is_empty(), "nothing recorded");
    // With a new enough git, the hook works again.
    fake_git(&sb, "2.50.0", false);
    alice.read("README.md");
    assert_eq!(sb.sql("SELECT id FROM txn", &[]).len(), 1, "recorded again");
}

#[test]
fn with_git_2_39_the_sync_of_a_workspace_with_uncommitted_changes_still_merges() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES));
    fake_git(&sb, "2.39.5", true);
    let alice = ClaudeAgent::new(&sb, "cc-alice", sb.wt("a"));
    let bob = ClaudeAgent::new(&sb, "cc-bob", sb.wt("b"));
    alice.read("pkg/geo.py");
    alice.edit("pkg/report.py", "def summary(w, h):", "def double(w, h):\n    return geo.area(w, h) * 2\n\n\ndef summary(w, h):");
    bob.read("pkg/geo.py");
    bob.edit("pkg/geo.py", AREA_SIG.0, AREA_SIG.1);
    bob.edit("pkg/report.py", "str(geo.area(w, h))", "str(geo.area(w, h, 1))");
    commit_all(sb.wt("b"), "bob: unit");
    assert_eq!(land(&sb, sb.wt("b"), NO_ARGS).result, "landed");
    let next = alice.read("README.md");
    assert!(is_ancestor(sb.wt("a"), "main", "HEAD"), "main was merged in: {}", next.context);
    assert!(sb.read_file(sb.wt("a"), "pkg/report.py").contains("def double(w, h):"), "the uncommitted change is kept");
    assert!(git(sb.wt("a"), &["status", "--porcelain"]).contains("pkg/report.py"), "and still uncommitted");
    assert!(next.context.contains("merged main"), "{}", next.context);
    let log = sb.errors_log().unwrap_or_default();
    assert!(!log.contains("merge-tree"), "{log}");
}
