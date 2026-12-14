//! Conformance: the git hooks `mascc setup` installs: marked blocks in <git-common-dir>/hooks that run
//! `mascc check --all --warn` after merges, rebases and commits (post-merge, post-rewrite, post-commit), and adopt new
//! workspaces (post-checkout); `mascc uninstall --git-hooks` removes them.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use mascc_conformance::sandbox_env::{sb_git, write_local_policy};
use mascc_conformance::*;
use regex::Regex;
use serde_json::{json, Value};

const FILES: &[(&str, &str)] = &[
    ("src/app.py", "def foo(a):\n    return a * 2\n"),
    ("src/util.py", "from app import foo\n\nRATE = 3\n\n\ndef triple_foo(x):\n    return foo(x) * RATE\n"),
];

/// The markers around mascc's block in a git hook file.
const BLOCK_START: &str = "# >>> mascc >>>";
const BLOCK_END: &str = "# <<< mascc <<<";
/// The hooks that run check, and the one that adopts workspaces.
const GIT_HOOKS: [&str; 3] = ["post-merge", "post-rewrite", "post-commit"];
const CHECKOUT_HOOK: &str = "post-checkout";

fn hook_file(sb: &Sandbox, name: &str) -> PathBuf {
    sb.main.join(".git").join("hooks").join(name)
}

fn count(s: &str, sub: &str) -> usize {
    s.matches(sub).count()
}

fn is_executable(f: &Path) -> bool {
    fs::metadata(f).expect("stat").permissions().mode() & 0o111 == 0o111
}

fn rx(re: &str) -> Regex {
    Regex::new(re).expect("a regex")
}

fn check_line() -> Regex {
    rx(r" check --all --warn --quiet\b")
}

fn read(f: &Path) -> String {
    fs::read_to_string(f).unwrap_or_else(|e| panic!("read {}: {e}", f.display()))
}

fn write_mode(f: &Path, text: &str, mode: u32) {
    fs::create_dir_all(f.parent().expect("a parent")).expect("mkdir");
    fs::write(f, text).expect("write");
    fs::set_permissions(f, fs::Permissions::from_mode(mode)).expect("chmod");
}

/// A sandbox whose removal is retried: the background check may still be writing when a test ends.
struct Sb(Sandbox);

impl std::ops::Deref for Sb {
    type Target = Sandbox;
    fn deref(&self) -> &Sandbox {
        &self.0
    }
}

impl Drop for Sb {
    fn drop(&mut self) {
        if std::env::var_os("MASCC_CONF_KEEP").is_some() {
            return;
        }
        for _ in 0..=10 {
            if fs::remove_dir_all(&self.0.base).is_ok() || !self.0.base.exists() {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

fn sandbox() -> Sb {
    Sb(Sandbox::with(RepoOptions::new().files(FILES)))
}

// TS: 'setup --git-hooks replaces the block of an older version (check --all --notify), and keeps the rest'
#[test]
fn setup_git_hooks_replaces_the_block_of_an_older_version() {
    let sb = sandbox();
    let old = [
        BLOCK_START,
        "# Queue mascc notifications for agents affected by this change (mascc setup --git-hooks).",
        "( unset GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE GIT_PREFIX; '/old/node' --no-warnings '/old/mascc/cli.js' check --all --notify --quiet >/dev/null 2>&1 || true ) </dev/null >/dev/null 2>&1 &",
        BLOCK_END,
    ]
    .join("\n");
    for h in GIT_HOOKS {
        write_mode(&hook_file(&sb, h), &format!("#!/bin/sh\necho mine\n\n{old}\n"), 0o755);
    }
    let out = sb.mascc(&argv![cmd::SETUP, "--no-hooks", "--git-hooks", "--verbose"], &sb.main);
    assert_eq!(out.code, 0, "{}", out.stderr);
    for h in GIT_HOOKS {
        assert!(out.stdout.contains(&format!("updated: {}", hook_file(&sb, h).s())), "{}", out.stdout);
        let text = read(&hook_file(&sb, h));
        assert_eq!(count(&text, BLOCK_START), 1);
        assert!(check_line().is_match(&text), "{text}");
        assert!(!text.contains("--notify") && !text.contains(" conflicts --all") && !text.contains("/old/mascc/cli.js"), "{text}");
        assert!(text.starts_with("#!/bin/sh\necho mine\n"), "{text}");
    }
    let mut roots = vec![sb.main.clone()];
    roots.extend(sb.workspaces().into_values());
    for root in roots {
        assert!(!root.join(".claude").join("settings.local.json").exists(), "--no-hooks: no agent hooks");
    }
}

// TS: '--no-git-hooks leaves git hooks alone; plain setup installs all four (post-checkout too), executable'
#[test]
fn no_git_hooks_leaves_git_hooks_alone_plain_setup_installs_all_four() {
    let sb = sandbox();
    let all_hooks: Vec<&str> = GIT_HOOKS.iter().copied().chain([CHECKOUT_HOOK]).collect();
    let plain = sb.mascc(&argv![cmd::SETUP, "--no-git-hooks"], &sb.main);
    assert_eq!(plain.code, 0, "{}", plain.stderr);
    for h in &all_hooks {
        assert!(!hook_file(&sb, h).exists(), "{h} untouched with --no-git-hooks");
    }

    let dry = sb.mascc(&argv![cmd::SETUP, "--dry-run"], &sb.main);
    assert!(dry.stdout.contains(&format!("would install: {}", hook_file(&sb, CHECKOUT_HOOK).s())), "{}", dry.stdout);
    let full = sb.mascc(cmd::SETUP, &sb.main);
    assert_eq!(full.code, 0, "{}", full.stderr);
    assert!(
        rx(r"Git hooks: installed \(post-merge, post-rewrite, post-commit, post-checkout\)\.").is_match(&full.stdout),
        "{}",
        full.stdout
    );
    assert!(rx(r"worktree adopt --quiet").is_match(&read(&hook_file(&sb, CHECKOUT_HOOK))));
    assert_eq!(sb.mascc(cmd::UNINSTALL, &sb.main).code, 0);
    for h in &all_hooks {
        assert!(!hook_file(&sb, h).exists(), "{h}: plain uninstall removes the git hooks too");
    }

    let dry2 = sb.mascc(&argv![cmd::SETUP, "--git-hooks", "--dry-run"], &sb.main);
    assert_eq!(dry2.code, 0, "{}", dry2.stderr);
    for h in GIT_HOOKS {
        assert!(dry2.stdout.contains(&format!("would install: {}", hook_file(&sb, h).s())), "{}", dry2.stdout);
        assert!(!hook_file(&sb, h).exists(), "dry run writes nothing");
    }

    let out = sb.mascc(&argv![cmd::SETUP, "--git-hooks", "--verbose"], &sb.main);
    assert_eq!(out.code, 0, "{}", out.stderr);
    for h in GIT_HOOKS {
        let f = hook_file(&sb, h);
        assert!(out.stdout.contains(&format!("installed: {}", f.s())), "{}", out.stdout);
        let text = read(&f);
        assert!(text.starts_with("#!/bin/sh\n"));
        assert_eq!(count(&text, BLOCK_START), 1);
        assert_eq!(count(&text, BLOCK_END), 1);
        assert!(check_line().is_match(&text), "{text}");
        assert!(rx(r"\|\| true\b").is_match(&text), "the check never fails the git command");
        assert!(rx(r"(?m)&$").is_match(&text), "it runs in the background");
        assert!(is_executable(&f));
    }

    let again = sb.mascc(&argv![cmd::SETUP, "--git-hooks", "--verbose"], &sb.main);
    assert_eq!(again.code, 0, "{}", again.stderr);
    for h in GIT_HOOKS {
        assert!(again.stdout.contains(&format!("already up to date: {}", hook_file(&sb, h).s())), "{}", again.stdout);
        assert_eq!(count(&read(&hook_file(&sb, h)), BLOCK_START), 1);
    }

    let plain_un = sb.mascc(&argv![cmd::UNINSTALL, "--scope", "local"], &sb.main);
    assert_eq!(plain_un.code, 0, "{}", plain_un.stderr);
    for h in GIT_HOOKS {
        assert!(hook_file(&sb, h).exists(), "uninstall --scope leaves git hooks alone");
    }

    let un = sb.mascc(&argv![cmd::UNINSTALL, "--git-hooks"], &sb.main);
    assert_eq!(un.code, 0, "{}", un.stderr);
    for h in GIT_HOOKS {
        assert!(un.stdout.contains(&format!("deleted: {}", hook_file(&sb, h).s())), "{}", un.stdout);
        assert!(!hook_file(&sb, h).exists(), "only the shebang was left, so the file goes");
    }
}

// TS: 'existing hooks keep their content and gain the executable bit'
#[test]
fn existing_hooks_keep_their_content_and_gain_the_executable_bit() {
    let sb = sandbox();
    let f = hook_file(&sb, "post-merge");
    let orig = "#!/bin/sh\n# lint after merge\necho merged >> /dev/null\n";
    write_mode(&f, orig, 0o644);
    let py = hook_file(&sb, "post-rewrite");
    write_mode(&py, "#!/usr/bin/env python3\nprint(\"hi\")\n", 0o755);

    let out = sb.mascc(&argv![cmd::SETUP, "--git-hooks", "--verbose"], &sb.main);
    assert_eq!(out.code, 1, "a non-shell hook is reported");
    assert!(rx(r"post-rewrite: not a shell script").is_match(&out.stderr), "{}", out.stderr);
    assert_eq!(read(&py), "#!/usr/bin/env python3\nprint(\"hi\")\n", "non-shell hook untouched");

    let text = read(&f);
    assert!(text.starts_with(orig), "original content kept, block appended");
    assert_eq!(count(&text, BLOCK_START), 1);
    assert!(is_executable(&f));
    assert!(hook_file(&sb, "post-commit").exists());

    sb.mascc(&argv![cmd::SETUP, "--git-hooks", "--verbose"], &sb.main);
    assert_eq!(read(&f), text, "idempotent");

    let un = sb.mascc(&argv![cmd::UNINSTALL, "--git-hooks"], &sb.main);
    assert_eq!(un.code, 0, "{}", un.stderr);
    assert!(un.stdout.contains(&format!("removed: {}", f.s())), "{}", un.stdout);
    assert_eq!(read(&f), orig);
    assert!(!hook_file(&sb, "post-commit").exists());
}

// TS: 'refuses when core.hooksPath is set, unless --force (which writes there)'
#[test]
fn refuses_when_core_hooks_path_is_set_unless_force() {
    let sb = sandbox();
    git(&sb.main, &["config", "core.hooksPath", ".husky"]);
    let out = sb.mascc(&argv![cmd::SETUP, "--git-hooks", "--verbose"], &sb.main);
    assert_eq!(out.code, 1);
    assert!(rx(r"core\.hooksPath is set").is_match(&out.stderr), "{}", out.stderr);
    assert!(rx(r"--force").is_match(&out.stderr), "{}", out.stderr);
    for h in GIT_HOOKS {
        assert!(!hook_file(&sb, h).exists());
    }
    assert!(!sb.main.join(".husky").exists());

    let forced = sb.mascc(&argv![cmd::SETUP, "--git-hooks", "--force", "--verbose"], &sb.main);
    assert_eq!(forced.code, 0, "{}", forced.stderr);
    for h in GIT_HOOKS {
        assert!(read(&sb.main.join(".husky").join(h)).contains(BLOCK_START));
    }

    let un = sb.mascc(&argv![cmd::UNINSTALL, "--git-hooks"], &sb.main);
    assert_eq!(un.code, 0, "{}", un.stderr);
    for h in GIT_HOOKS {
        assert!(!sb.main.join(".husky").join(h).exists());
    }
}

// TS: 'a real git merge queues a notification for the affected agent'
#[test]
fn a_real_git_merge_queues_a_notification_for_the_affected_agent() {
    let sb = sandbox();
    let inst = sb.mascc(&argv![cmd::SETUP, "--git-hooks", "--verbose"], &sb.main);
    assert_eq!(inst.code, 0, "{}", inst.stderr);
    // Stale reads rated by lines read (symbol-aware severity is covered in write-skew); automation.sync advise: under
    // auto, findings about landed commits are left to the sync.
    write_local_policy(&sb, &json!({"landing": {"stale_reads": "lines"}, "automation": {"sync": "advise"}}));
    // alice reads util.py and edits app.py in wt-a; bob changes util.py L3 in wt-b
    let alice = ClaudeAgent::new(&sb, "alice", sb.wt("a"));
    alice.read("src/util.py");
    alice.edit("src/app.py", "a * 2", "a * 3");
    ClaudeAgent::new(&sb, "bob", sb.wt("b")).edit("src/util.py", "RATE = 3", "RATE = 4");
    sb_git(&sb, sb.wt("b"), &["commit", "-q", "-am", "bob: rate"]);
    sb_git(&sb, &sb.main, &["merge", "-q", "--no-ff", "--no-edit", "b"]); // post-merge runs mascc check in the background

    let mut rows: Vec<Value> = Vec::new();
    let mut waited = 0;
    while waited < 5000 && rows.is_empty() {
        rows = sb.sql(
            "SELECT kind, path, message FROM notification WHERE recipient_session = 'alice' AND dedupe_key LIKE 'check:%'",
            &[],
        );
        if rows.is_empty() {
            std::thread::sleep(Duration::from_millis(100));
        }
        waited += 100;
    }
    assert_eq!(rows.len(), 1, "the post-merge hook queued a notification within 5 s");
    assert_eq!(rows[0]["kind"], "stale_read");
    assert_eq!(rows[0]["path"], "src/util.py");
    assert!(rx(r"^Re-read src/util\.py").is_match(rows[0]["message"].as_str().unwrap_or("")), "{}", rows[0]["message"]);
    std::thread::sleep(Duration::from_millis(300)); // let the background job exit before cleanup
}

// A landing's own git work runs no hooks of the repository (else every candidate checkout fired
// post-checkout, `mascc worktree adopt` on mascc's own candidate, and every candidate commit post-commit/post-merge,
// `mascc check --all` in the background: 15 piled up). Only the moved target checkout's post-merge runs, once, as
// `git merge` would run it there. And `mascc worktree adopt` refuses a directory under the candidates directory.
#[test]
fn a_landing_runs_no_hooks_in_its_candidates_and_adopt_refuses_them() {
    let sb = sandbox();
    let log = sb.base.join("hooks.log");
    for name in ["post-checkout", "post-commit", "post-merge", "post-rewrite"] {
        write_mode(&hook_file(&sb, name), &format!("#!/bin/sh\necho \"{name} $PWD\" >> '{}'\n", log.display()), 0o755);
    }
    // main moves on, so the landing builds a merge commit in a candidate.
    sb.write_file(&sb.main, "src/other.py", "X = 1\n");
    sb_git(&sb, &sb.main, &["add", "-A"]);
    sb_git(&sb, &sb.main, &["commit", "-q", "-m", "main: other"]);
    fs::remove_file(&log).ok(); // that commit's own post-commit
    let alice = ClaudeAgent::new(&sb, "alice", sb.wt("a"));
    alice.edit("src/app.py", "a * 2", "a * 3");
    alice.commit("alice: triple");
    fs::remove_file(&log).ok();
    let r = mascc_conformance::scenario::land(&sb, sb.wt("a"), &[] as &[&str]);
    assert_eq!(r.result, land::LANDED, "{}", r.raw);
    let ran = fs::read_to_string(&log).unwrap_or_default();
    let lines: Vec<&str> = ran.lines().collect();
    assert!(lines.iter().all(|l| l.starts_with("post-merge ")), "only the target checkout's post-merge: {ran}");
    assert!(lines.len() <= 1, "{ran}");
    assert!(!ran.contains("candidates"), "{ran}");

    // A checkout under the candidates directory (made as an older mascc made them, with the hooks on) is not adopted.
    let data_dir = sb.store_path().parent().unwrap().to_path_buf();
    let cand = data_dir.join("candidates").join("txn99-1-1");
    sb_git(&sb, &sb.main, &["-c", "core.hooksPath=/dev/null", "worktree", "add", "-q", "--detach", cand.to_str().unwrap(), "main"]);
    let a = sb.mascc(&argv![cmd::WORKTREE, "adopt"], &cand);
    assert_eq!(a.code, 1, "{}{}", a.stdout, a.stderr);
    assert!(a.stderr.contains("candidate checkout"), "{}", a.stderr);
    let known = sb.sql("SELECT locator FROM workspace", &[]);
    assert!(!known.iter().any(|w| w["locator"].as_str().unwrap_or("").contains("candidates")), "{known:?}");
}
