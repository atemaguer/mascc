//! Conformance: `mascc setup` and `mascc uninstall` as files on disk: Claude Code's settings files (local, project and
//! user scope), the repository's info/exclude, Codex's sandbox block in .codex/config.toml; and the command names.

use std::fs;
use std::path::{Path, PathBuf};

use mascc_conformance::sandbox_env::{has_store, mascc_hooks, re, read_json, sb_git};
use mascc_conformance::*;
use regex::Regex;
use serde_json::{json, Value};

/// The Claude Code events mascc registers: tool events (matcher "*"), lifecycle events.
const TOOL_EVENTS: &[&str] = &["PreToolUse", "PostToolUse", "PostToolUseFailure", "PermissionDenied"];
const LIFECYCLE_EVENTS: &[&str] = &[
    "SessionStart",
    "SessionEnd",
    "SubagentStart",
    "SubagentStop",
    "CwdChanged",
    "Stop",
    "TaskCompleted",
    "PostToolBatch",
    "UserPromptSubmit",
];
/// A hook entry written by an older mascc installed elsewhere.
const STALE: &str = "MASCC_HOOK=1 '/old/node' --no-warnings '/old/place/cli.js' hook";
const CLAUDE_HOOK: &str = r"^MASCC_HOOK=1 .+ hook --agent claude-code$";

fn all_events() -> Vec<&'static str> {
    TOOL_EVENTS.iter().chain(LIFECYCLE_EVENTS).copied().collect()
}

/// What `mascc setup` installs for Claude Code by default: also the workspace hooks.
fn setup_events() -> Vec<&'static str> {
    let mut v = all_events();
    v.extend(["WorktreeCreate", "WorktreeRemove"]);
    v
}

fn other() -> Value {
    json!({"type": "command", "command": "other-tool --log"})
}

fn rx(s: &str) -> Regex {
    Regex::new(s).unwrap_or_else(|e| panic!("regex {s}: {e}"))
}

fn assert_match(text: &str, pattern: &str) {
    assert!(rx(pattern).is_match(text), "/{pattern}/ in:\n{text}");
}

fn assert_no_match(text: &str, pattern: &str) {
    assert!(!rx(pattern).is_match(text), "not /{pattern}/ in:\n{text}");
}

fn count(text: &str, pattern: &str) -> usize {
    rx(pattern).find_iter(text).count()
}

fn write_json(file: &Path, v: &Value) {
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(file, format!("{}\n", serde_json::to_string_pretty(v).unwrap())).unwrap();
}

/// Number of mascc entries per event.
fn our_counts(s: &Value) -> Vec<(String, usize)> {
    s["hooks"]
        .as_object()
        .map(|hooks| {
            hooks
                .iter()
                .map(|(ev, groups)| {
                    let n = groups
                        .as_array()
                        .into_iter()
                        .flatten()
                        .flat_map(|g| g["hooks"].as_array().cloned().unwrap_or_default())
                        .filter(|h| h["command"].as_str().is_some_and(|c| c.starts_with("MASCC_HOOK=1")))
                        .count();
                    (ev.clone(), n)
                })
                .collect()
        })
        .unwrap_or_default()
}

fn local_file(root: &Path) -> PathBuf {
    root.join(".claude").join("settings.local.json")
}

fn roots(sb: &Sandbox) -> Vec<PathBuf> {
    let mut v = vec![sb.main.clone()];
    v.extend(sb.workspaces().into_values());
    v
}

fn exclude_file(sb: &Sandbox) -> PathBuf {
    sb.main.join(".git").join("info").join("exclude")
}

fn read(f: impl AsRef<Path>) -> String {
    let f = f.as_ref();
    fs::read_to_string(f).unwrap_or_else(|e| panic!("read {}: {e}", f.display()))
}

fn keys(v: &Value) -> Vec<String> {
    v.as_object().map(|o| o.keys().cloned().collect()).unwrap_or_default()
}

fn sorted(mut v: Vec<String>) -> Vec<String> {
    v.sort();
    v
}

fn strs(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

fn fresh() -> Sandbox {
    Sandbox::with(RepoOptions::new().no_setup())
}

fn bare() -> Sandbox {
    Sandbox::with(RepoOptions::new().no_setup().workspaces(&[]))
}

/// `mascc --version`: the version and the commit the binary was built from, anywhere (no
/// repository, no git check), exit 0.
#[test]
fn version_names_the_version_and_the_commit_it_was_built_from() {
    let sb = bare();
    let manifest = fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../Cargo.toml")).unwrap();
    let version = manifest.lines().find_map(|l| l.strip_prefix("version = \"")).and_then(|v| v.strip_suffix('"')).expect("the workspace version");
    for flag in ["--version", "-V"] {
        for cwd in [sb.main.clone(), sb.base.clone()] {
            let r = sb.mascc(&[flag], &cwd);
            assert_eq!(r.code, 0, "{flag}: {}", r.stderr);
            let line = r.stdout.trim_end();
            assert!(rx(&format!(r"^mascc {} \(([0-9a-f]{{40}}(-dirty)?|unknown)\)$", regex::escape(version))).is_match(line), "{flag}: {line}");
        }
    }
}

// TS: 'conformance: the command names of before 2026-11-07 are unknown commands; the new ones exist'
#[test]
fn the_command_names_of_before_2026_11_07_are_unknown_commands_the_new_ones_exist() {
    let sb = bare();
    for old in ["init", "install", "commit", "green"] {
        let res = sb.mascc(&[old], &sb.main);
        assert_eq!(res.code, 1, "{old}");
        assert!(rx(&format!("^mascc: unknown command '{}'", regex::escape(old))).is_match(&res.stderr), "{old}: {}", res.stderr);
        assert!(!has_store(&sb), "{old} did nothing");
    }
    let help = sb.mascc(&["--help"], &sb.main).stdout;
    for c in [cmd::SETUP, cmd::CHECK, cmd::DONE, cmd::DROP, cmd::TEST_STATUS] {
        assert!(rx(&format!("(?m)^  {} ", regex::escape(c[0]))).is_match(&help), "{}: {help}", c[0]);
        assert_eq!(sb.mascc(&argv![c, "--help"], &sb.main).code, 0, "{}", c[0]);
    }
    for old in ["init", "install", "commit", "green"] {
        assert!(!rx(&format!("(?m)^  {} ", regex::escape(old))).is_match(&help), "{old}");
    }
    // `check` takes --warn; --notify is gone.
    assert_eq!(sb.mascc(&argv![cmd::SETUP, "--no-hooks"], &sb.main).code, 0);
    assert!(!local_file(&sb.main).exists(), "--no-hooks installs no agent hooks");
    let notify = sb.mascc(&argv![cmd::CHECK, "--all", "--notify"], &sb.main);
    assert_ne!(notify.code, 0);
    assert_match(&notify.stderr, "--notify");
    assert_ne!(sb.mascc(&argv![cmd::CHECK, "--all", "--warn"], &sb.main).code, 2);
    assert_eq!(sb.mascc(&argv![cmd::SETUP, "--no-hooks", "--print"], &sb.main).code, 1, "--no-hooks with --print is a usage error");
}

// ---------------------------------------------------------------- setup / uninstall for Claude Code

// TS: 'local scope writes every workspace, enables the repo, and is idempotent'
#[test]
fn claude_local_scope_writes_every_workspace_enables_the_repo_and_is_idempotent() {
    let sb = fresh();
    let r = sb.mascc(&argv![cmd::SETUP, "--verbose", "--no-policy"], sb.wt("a"));
    assert_eq!(r.code, 0, "{}", r.stderr);
    assert!(has_store(&sb));
    assert_match(
        &r.stdout,
        r"Claude Code: hooks installed in 3 workspaces \(\.claude/settings\.local\.json\), with the workspace hooks\.",
    );
    assert_match(&r.stdout, r"Done\. Start your agents as usual\.\n$");
    let mut commands: Vec<String> = Vec::new();
    for root in roots(&sb) {
        assert_match(&r.stdout, &format!("installed: {}", re(local_file(&root).s())));
        let s = read_json(local_file(&root));
        assert_eq!(sorted(keys(&s["hooks"])), sorted(strs(&setup_events())));
        for c in mascc_hooks(&s).1 {
            if !commands.contains(&c) {
                commands.push(c);
            }
        }
    }
    assert_eq!(commands.len(), 1, "{}", commands.join(" | "));
    assert_match(&commands[0], CLAUDE_HOOK);
    let contents: Vec<String> = roots(&sb).iter().map(|root| read(local_file(root))).collect();
    assert!(contents[0].ends_with("}\n") && contents[0].contains("\n  \"hooks\""));

    let again = sb.mascc(&argv![cmd::SETUP, "--verbose", "--no-policy"], &sb.main);
    assert_eq!(again.code, 0, "{}", again.stderr);
    assert_eq!(count(&again.stdout, " {2}already up to date"), roots(&sb).len() + 4, "every hook file and the four git hooks");
    assert_eq!(roots(&sb).iter().map(|root| read(local_file(root))).collect::<Vec<_>>(), contents);
    // settings.local.json must not show up as an untracked file in any workspace
    for root in roots(&sb) {
        assert_eq!(git(&root, &["status", "--porcelain"]), "");
    }
    assert!(!sb.home.join(".claude").exists(), "user scope untouched");
}

// TS: 'preserves unrelated keys and other hooks; replaces stale mascc entries'
#[test]
fn claude_preserves_unrelated_keys_and_other_hooks_replaces_stale_mascc_entries() {
    let sb = fresh();
    let file = local_file(&sb.main);
    write_json(
        &file,
        &json!({
            "permissions": {"allow": ["Read"]},
            "hooks": {
                "PreToolUse": [{"matcher": "*", "hooks": [other()]}, {"matcher": "*", "hooks": [{"type": "command", "command": STALE}]}],
                "Notification": [{"hooks": [other()]}],
                "SessionEnd": [{"hooks": [{"type": "command", "command": STALE}]}],
            },
        }),
    );
    let r = sb.mascc(cmd::SETUP, &sb.main);
    assert_eq!(r.code, 0, "{}", r.stderr);
    let s = read_json(&file);
    assert_eq!(s["permissions"], json!({"allow": ["Read"]}));
    assert_eq!(s["hooks"]["Notification"], json!([{"hooks": [other()]}]));
    assert_eq!(s["hooks"]["PreToolUse"][0], json!({"matcher": "*", "hooks": [other()]}));
    let counts = our_counts(&s);
    assert_eq!(counts.iter().filter(|(_, n)| *n > 0).count(), 15);
    for (ev, n) in &counts {
        assert_eq!(*n, if ev == "Notification" { 0 } else { 1 }, "{ev}");
    }
    let commands = mascc_hooks(&s).1;
    assert_eq!(commands.len(), 1);
    assert_ne!(commands[0], STALE);
    assert_match(&commands[0], CLAUDE_HOOK);

    let u = sb.mascc(cmd::UNINSTALL, &sb.main);
    assert_eq!(u.code, 0, "{}", u.stderr);
    assert_eq!(
        read_json(&file),
        json!({"permissions": {"allow": ["Read"]}, "hooks": {"PreToolUse": [{"matcher": "*", "hooks": [other()]}], "Notification": [{"hooks": [other()]}]}})
    );
    assert!(has_store(&sb), "store kept");
}

// TS: 'local excludes are shared, marked, idempotent, and removed only for the selected agent'
#[test]
fn claude_local_excludes_are_shared_marked_idempotent_and_removed_only_for_the_selected_agent() {
    let sb = fresh();
    let exclude = exclude_file(&sb);
    let original = "# my rules\nnotes.txt\n";
    fs::write(&exclude, original).unwrap();
    let install = || sb.mascc(&argv![cmd::SETUP, "--agent", "all", "--scope", "local", "--no-policy"], sb.wt("a"));
    assert_eq!(install().code, 0);
    let once = read(&exclude);
    assert_match(&once, r"# mascc local hooks \(claude-code\)\n/\.claude/settings.local.json\n");
    assert_match(&once, r"# mascc local hooks \(codex\)\n/\.codex/hooks.json\n");
    assert_eq!(install().code, 0);
    assert_eq!(read(&exclude), once);
    for root in roots(&sb) {
        assert_eq!(git(&root, &["status", "--porcelain"]), "");
    }
    assert!(!sb.main.join(".gitignore").exists());

    let uninstall = |agent: &str| sb.mascc(&argv![cmd::UNINSTALL, "--agent", agent, "--scope", "local"], sb.wt("b"));
    assert_eq!(uninstall("codex").code, 0);
    let claude_only = read(&exclude);
    assert_no_match(&claude_only, "codex");
    assert_match(&claude_only, "claude-code");
    assert_eq!(uninstall("codex").code, 0);
    assert_eq!(read(&exclude), claude_only);
    assert_eq!(uninstall("claude-code").code, 0);
    assert_eq!(read(&exclude), original);
    assert_eq!(uninstall("all").code, 0);
    assert_eq!(read(&exclude), original);
}

// TS: 'pre-existing hook exclude rules remain user-owned'
#[test]
fn claude_pre_existing_hook_exclude_rules_remain_user_owned() {
    let sb = fresh();
    let exclude = exclude_file(&sb);
    let original = "# user hook rules\n.claude/settings.local.json\n/.codex/hooks.json\n";
    fs::write(&exclude, original).unwrap();
    assert_eq!(sb.mascc(&argv![cmd::SETUP, "--agent", "all"], &sb.main).code, 0);
    assert_eq!(read(&exclude), format!("{original}# mascc local config (codex)\n/.codex/config.toml\n# mascc default policy\n/.mascc/policy.json\n"));
    assert_eq!(sb.mascc(&argv![cmd::UNINSTALL, "--agent", "all"], &sb.main).code, 0);
    assert_eq!(read(&exclude), original);
}

// TS: 'uninstall prunes hooks key entirely and reports files without our hooks'
#[test]
fn claude_uninstall_prunes_hooks_key_entirely_and_reports_files_without_our_hooks() {
    let sb = fresh();
    assert_eq!(sb.mascc(cmd::SETUP, &sb.main).code, 0);
    let u = sb.mascc(cmd::UNINSTALL, &sb.main);
    assert_eq!(u.code, 0, "{}", u.stderr);
    for root in roots(&sb) {
        assert_eq!(read_json(local_file(&root)), json!({}));
    }
    let again = sb.mascc(&argv![cmd::UNINSTALL, "--all"], &sb.main);
    assert_eq!(again.code, 0, "{}", again.stderr);
    assert_eq!(count(&again.stdout, "not installed"), roots(&sb).len() + 2);
    assert!(!sb.main.join(".claude").join("settings.json").exists(), "no file created");
    assert!(!sb.home.join(".claude").exists(), "no file created");
}

// TS: 'invalid JSON is refused and left untouched'
#[test]
fn claude_invalid_json_is_refused_and_left_untouched() {
    let sb = fresh();
    let bad = local_file(&sb.wt("b"));
    fs::create_dir_all(bad.parent().unwrap()).unwrap();
    fs::write(&bad, "{ \"hooks\": ").unwrap();
    let r = sb.mascc(cmd::SETUP, &sb.main);
    assert_eq!(r.code, 1);
    assert_match(&r.stderr, "invalid JSON");
    assert_eq!(read(&bad), "{ \"hooks\": ");
    assert!(local_file(&sb.main).exists(), "other workspaces still installed");
    let u = sb.mascc(cmd::UNINSTALL, &sb.main);
    assert_eq!(u.code, 1);
    assert_eq!(read(&bad), "{ \"hooks\": ");
}

// TS: '--print emits valid JSON for every event and writes nothing'
#[test]
fn claude_print_emits_valid_json_for_every_event_and_writes_nothing() {
    let sb = fresh();
    let outside = sb.base.join("norepo");
    fs::create_dir(&outside).unwrap();
    let r = sb.mascc(&argv![cmd::SETUP, "--print"], &outside);
    assert_eq!(r.code, 0, "{}", r.stderr);
    let parsed: Value = serde_json::from_str(&r.stdout).unwrap();
    assert_eq!(sorted(keys(&parsed)), vec!["hooks".to_string()]);
    assert_eq!(sorted(keys(&parsed["hooks"])), sorted(strs(&all_events())));
    let commands = mascc_hooks(&parsed).1;
    assert_eq!(commands.len(), 1);
    assert_match(&commands[0], CLAUDE_HOOK);
    // A matcher on tool events only; one entry per event, with a timeout.
    for ev in TOOL_EVENTS {
        assert_eq!(parsed["hooks"][ev][0]["matcher"], "*", "{ev}");
    }
    for ev in LIFECYCLE_EVENTS {
        assert!(!parsed["hooks"][ev][0].as_object().unwrap().contains_key("matcher"), "{ev}");
    }
    for g in parsed["hooks"].as_object().unwrap().values() {
        assert_eq!(g[0]["hooks"], json!([{"type": "command", "command": commands[0], "timeout": 10}]));
    }
    assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);
}

// TS: 'user scope honours HOME and CLAUDE_CONFIG_DIR'
#[test]
fn claude_user_scope_honours_home_and_claude_config_dir() {
    let sb = fresh();
    let r = sb.mascc(&argv![cmd::SETUP, "--scope", "user"], &sb.main);
    assert_eq!(r.code, 0, "{}", r.stderr);
    let home_file = sb.home.join(".claude").join("settings.json");
    assert_eq!(mascc_hooks(&read_json(&home_file)).0.len(), 13);
    assert!(!local_file(&sb.main).exists());

    let cfg = sb.home.join("cfg");
    let r2 = sb.mascc_with(&argv![cmd::SETUP, "--scope=user"], &sb.main, None, &[("CLAUDE_CONFIG_DIR", cfg.s())]);
    assert_eq!(r2.code, 0, "{}", r2.stderr);
    assert_eq!(mascc_hooks(&read_json(cfg.join("settings.json"))).0.len(), 13);

    assert_eq!(sb.mascc(&argv![cmd::UNINSTALL, "--scope", "user"], &sb.main).code, 0);
    assert_eq!(read_json(&home_file), json!({}));
}

// TS: 'project scope writes the current workspace only'
#[test]
fn claude_project_scope_writes_the_current_workspace_only() {
    let sb = fresh();
    let r = sb.mascc(&argv![cmd::SETUP, "--scope", "project"], sb.wt("a"));
    assert_eq!(r.code, 0, "{}", r.stderr);
    assert_match(&r.stdout, "commit");
    assert_eq!(mascc_hooks(&read_json(sb.wt("a").join(".claude").join("settings.json"))).0.len(), 15);
    assert!(!sb.main.join(".claude").exists());
}

// TS: '--dry-run writes nothing'
#[test]
fn claude_dry_run_writes_nothing() {
    let sb = fresh();
    let exclude = exclude_file(&sb);
    let original_exclude = read(&exclude);
    let r = sb.mascc(&argv![cmd::SETUP, "--dry-run"], &sb.main);
    assert_eq!(r.code, 0, "{}", r.stderr);
    assert_eq!(count(&r.stdout, "would install: "), roots(&sb).len() + 4, "every hook file and the four git hooks");
    assert_match(&r.stdout, r"would write \.mascc/policy\.json");
    assert!(!sb.main.join(".mascc").exists());
    for root in roots(&sb) {
        assert!(!root.join(".claude").exists());
    }
    assert!(!has_store(&sb), "repo not enabled");
    assert_eq!(read(&exclude), original_exclude);

    assert_eq!(sb.mascc(cmd::SETUP, &sb.main).code, 0);
    let before = read(local_file(&sb.main));
    let before_exclude = read(&exclude);
    let u = sb.mascc(&argv![cmd::UNINSTALL, "--dry-run"], &sb.main);
    assert_eq!(u.code, 0, "{}", u.stderr);
    assert_eq!(count(&u.stdout, "would remove"), roots(&sb).len());
    assert_eq!(read(local_file(&sb.main)), before);
    assert_eq!(read(&exclude), before_exclude);
}

// TS: 'errors: outside a repo, bad scope'
#[test]
fn claude_errors_outside_a_repo_bad_scope() {
    let sb = fresh();
    let outside = sb.base.join("norepo");
    fs::create_dir(&outside).unwrap();
    assert_eq!(sb.mascc(cmd::SETUP, &outside).code, 1);
    let r = sb.mascc(&argv![cmd::SETUP, "--scope", "nope"], &sb.main);
    assert_eq!(r.code, 1);
    assert_match(&r.stderr, "--scope must be one of");
    assert_eq!(sb.mascc(&argv![cmd::SETUP, "--help"], &sb.main).code, 0);
    assert_eq!(sb.mascc(&argv![cmd::UNINSTALL, "--help"], &sb.main).code, 0);
}

// ---------------------------------------------------------------- Codex's sandbox: setup lets git write in each
// workspace's git directories

const CODEX_HEAD: &str =
    "# mascc: let git write here under Codex's workspace-write sandbox (mascc setup adds this; mascc uninstall removes it)\n";

fn config(root: &Path) -> PathBuf {
    root.join(".codex").join("config.toml")
}

fn common(sb: &Sandbox) -> PathBuf {
    sb.main.join(".git")
}

fn dirs_of(sb: &Sandbox, root: &Path) -> Vec<String> {
    let mut v = vec![common(sb).s().to_string()];
    if root != sb.main {
        v.push(common(sb).join("worktrees").join(root.file_name().unwrap()).s().to_string());
    }
    v
}

/// mascc's block in .codex/config.toml.
fn block<S: AsRef<str>>(roots: &[S]) -> String {
    let list: Vec<String> = roots.iter().map(|r| to_json(&json!(r.as_ref()))).collect();
    format!("{CODEX_HEAD}sandbox_workspace_write.writable_roots = [{}]\n# mascc end\n", list.join(", "))
}

fn codex_setup() -> Vec<String> {
    argv![cmd::SETUP, "--agent", "codex", "--no-policy", "--no-git-hooks"]
}

// TS: "setup writes the common dir and the workspace's own git dir, idempotently; uninstall removes them"
#[test]
fn codex_setup_writes_the_common_dir_and_the_workspaces_own_git_dir_idempotently_uninstall_removes_them() {
    let sb = fresh();
    let r = sb.mascc(&codex_setup(), sb.wt("a"));
    assert_eq!(r.code, 0, "{}", r.stderr);
    assert_match(&r.stdout, "Codex: git may write its data under the workspace-write sandbox: added in 3 workspaces");
    assert_match(&r.stdout, "trust this repository");
    for root in roots(&sb) {
        let text = read(config(&root));
        assert_eq!(text, block(&dirs_of(&sb, &root)), "{}", root.display());
        assert_match(&text, r"(?m)^sandbox_workspace_write\.writable_roots = \[");
        assert_eq!(git(&root, &["status", "--porcelain"]), "", "excluded from git status");
    }
    let before: Vec<String> = roots(&sb).iter().map(|root| read(config(root))).collect();
    let again = sb.mascc(&codex_setup(), &sb.main);
    assert_eq!(again.code, 0, "{}", again.stderr);
    assert_match(&again.stdout, "already there in 3 workspaces");
    assert_eq!(roots(&sb).iter().map(|root| read(config(root))).collect::<Vec<_>>(), before);

    let u = sb.mascc(&argv![cmd::UNINSTALL, "--agent", "codex"], &sb.main);
    assert_eq!(u.code, 0, "{}", u.stderr);
    for root in roots(&sb) {
        assert!(!config(&root).exists(), "the file was only mascc's block");
    }
    assert_no_match(&read(exclude_file(&sb)), r"config\.toml");
    assert_eq!(sb.mascc(&argv![cmd::UNINSTALL, "--agent", "codex"], &sb.main).code, 0, "twice is fine");
}

// TS: "the user's own config is kept, and the user's writable roots stay (the project's list replaces them)"
#[test]
fn codex_the_users_own_config_is_kept_and_the_users_writable_roots_stay() {
    let sb = fresh();
    let own = "# my Codex settings\nmodel = \"gpt-x\"\n\n[features]\nhooks = true\n";
    fs::create_dir_all(config(&sb.main).parent().unwrap()).unwrap();
    fs::write(config(&sb.main), own).unwrap();
    fs::create_dir(sb.home.join(".codex")).unwrap();
    fs::write(sb.home.join(".codex").join("config.toml"), "[sandbox_workspace_write]\nwritable_roots = [\"/opt/cache\", '/srv/data']\n")
        .unwrap();
    assert_eq!(sb.mascc(&codex_setup(), &sb.main).code, 0);
    let text = read(config(&sb.main));
    assert_eq!(text, format!("{}\n{own}", block(&[common(&sb).s(), "/opt/cache", "/srv/data"])));
    assert_eq!(sb.mascc(&codex_setup(), &sb.main).code, 0);
    assert_eq!(read(config(&sb.main)), text, "idempotent");
    assert_eq!(sb.mascc(&argv![cmd::UNINSTALL, "--agent", "codex"], &sb.main).code, 0);
    assert_eq!(read(config(&sb.main)), own);
}

// TS: 'a project config with its own [sandbox_workspace_write], or a tracked one, is not edited: setup says what to add'
#[test]
fn codex_a_project_config_with_its_own_table_or_a_tracked_one_is_not_edited() {
    let sb = fresh();
    let own = "[sandbox_workspace_write]\nnetwork_access = true\n";
    fs::create_dir_all(config(&sb.wt("a")).parent().unwrap()).unwrap();
    fs::write(config(&sb.wt("a")), own).unwrap();
    fs::create_dir(sb.wt("b").join(".codex")).unwrap();
    fs::write(config(&sb.wt("b")), "model = \"x\"\n").unwrap();
    git(sb.wt("b"), &["add", ".codex/config.toml"]);
    git(sb.wt("b"), &["commit", "-q", "-m", "codex config"]);
    let r = sb.mascc(&codex_setup(), &sb.main);
    assert_eq!(r.code, 0, "{}", r.stderr);
    assert_eq!(read(config(&sb.wt("a"))), own);
    let c = common(&sb);
    let c = re(c.s());
    assert_match(
        &r.stdout,
        &format!(
            r#"did not change .*wt-a/\.codex/config\.toml: it sets \[sandbox_workspace_write\] itself; add "{c}", "{c}/worktrees/wt-a" to its writable_roots"#
        ),
    );
    assert_eq!(read(config(&sb.wt("b"))), "model = \"x\"\n");
    assert_match(&r.stdout, r"did not change .*wt-b/\.codex/config\.toml: it is tracked by git");
    assert_match(&r.stdout, "added in 1 workspace");
}

// TS: '--print shows the block on stderr and keeps stdout JSON; a workspace created later gets its own block'
#[test]
fn codex_print_shows_the_block_on_stderr_a_workspace_created_later_gets_its_own_block() {
    let sb = fresh();
    let p = sb.mascc(&argv![cmd::SETUP, "--agent", "codex", "--print"], sb.wt("a"));
    assert_eq!(p.code, 0, "{}", p.stderr);
    let printed: Value = serde_json::from_str(&p.stdout).unwrap();
    assert!(printed.get("hooks").is_some_and(|h| !h.is_null()));
    assert!(p.stderr.contains(&block(&dirs_of(&sb, &sb.wt("a")))), "{}", p.stderr);
    assert!(!config(&sb.wt("a")).exists(), "--print writes nothing");

    assert_eq!(sb.mascc(&argv![cmd::SETUP, "--agent", "codex", "--no-policy"], &sb.main).code, 0);
    // The post-checkout hook adopts the new workspace: git runs it with this sandbox's environment.
    let later = sb.base.join("wt-later");
    sb_git(&sb, &sb.main, &["worktree", "add", "-q", "-b", "later", later.s()]);
    assert_eq!(read(config(&later)), block(&[common(&sb).s(), common(&sb).join("worktrees").join("wt-later").s()]));
    assert_eq!(git(&later, &["status", "--porcelain"]), "");
}

// ---------------------------------------------------------------- setup and uninstall edit settings in place (was
// test/install.test.ts)

fn claude_setup() -> Vec<String> {
    argv![cmd::SETUP, "--agent", "claude-code", "--no-policy", "--no-git-hooks"]
}

fn claude_uninstall() -> Vec<String> {
    argv![cmd::UNINSTALL, "--agent", "claude-code"]
}

// TS: 'another tool sharing a group with an old mascc entry keeps it; key and event order are kept; uninstall gives the file back'
#[test]
fn in_place_another_tool_sharing_a_group_keeps_it_order_kept_uninstall_gives_the_file_back() {
    let sb = bare();
    let file = local_file(&sb.main);
    let before = json!({
        "permissions": {"allow": ["Bash(ls)"]},
        "hooks": {"Notification": [{"hooks": [other()]}], "PreToolUse": [{"matcher": "*", "hooks": [other(), {"type": "command", "command": STALE}]}]},
        "model": "x",
    });
    write_json(&file, &before);
    assert_eq!(sb.mascc(&claude_setup(), &sb.main).code, 0);
    let s = read_json(&file);
    assert_eq!(keys(&s), strs(&["permissions", "hooks", "model"]));
    assert_eq!(keys(&s["hooks"])[..2], strs(&["Notification", "PreToolUse"])[..]);
    assert_eq!(s["hooks"]["PreToolUse"][0], json!({"matcher": "*", "hooks": [other()]}), "the old entry left the shared group");
    assert_eq!(s["hooks"]["PreToolUse"].as_array().unwrap().len(), 2);
    assert_match(s["hooks"]["PreToolUse"][1]["hooks"][0]["command"].as_str().unwrap(), CLAUDE_HOOK);
    let once = read(&file);
    assert_eq!(sb.mascc(&claude_setup(), &sb.main).code, 0);
    assert_eq!(read(&file), once, "idempotent");
    assert_eq!(sb.mascc(&claude_uninstall(), &sb.main).code, 0);
    let mut want = before.clone();
    want["hooks"] = json!({"Notification": [{"hooks": [other()]}], "PreToolUse": [{"matcher": "*", "hooks": [other()]}]});
    assert_eq!(read_json(&file), want);
}

// TS: '"hooks" that is not an object is refused and left as it was; uninstall leaves an empty "hooks" alone'
#[test]
fn in_place_hooks_that_is_not_an_object_is_refused_uninstall_leaves_an_empty_hooks_alone() {
    let sb = bare();
    let file = local_file(&sb.main);
    write_json(&file, &json!({"hooks": []}));
    let r = sb.mascc(&claude_setup(), &sb.main);
    assert_eq!(r.code, 1);
    assert_match(&r.stderr, r#""hooks" is not a JSON object"#);
    assert_eq!(read_json(&file), json!({"hooks": []}));
    write_json(&file, &json!({"hooks": {}}));
    let u = sb.mascc(&claude_uninstall(), &sb.main);
    assert_eq!(u.code, 0, "{}", u.stderr);
    assert_match(&u.stdout, "not installed");
    assert_eq!(read_json(&file), json!({"hooks": {}}));
}

// TS: "Codex: mascc's block from other roots is replaced; a user's table that already has the roots is left as it is"
#[test]
fn in_place_codex_block_from_other_roots_is_replaced_a_users_table_with_the_roots_is_left() {
    let sb = bare();
    let config = config(&sb.main);
    fs::create_dir_all(config.parent().unwrap()).unwrap();
    fs::write(&config, format!("{CODEX_HEAD}sandbox_workspace_write.writable_roots = [\"/old\"]\n# mascc end\n\nmodel = \"x\"\n")).unwrap();
    let codex = codex_setup();
    assert_eq!(sb.mascc(&codex, &sb.main).code, 0);
    let git_dir = to_json(&json!(sb.main.join(".git").s()));
    assert_eq!(read(&config), format!("{CODEX_HEAD}sandbox_workspace_write.writable_roots = [{git_dir}]\n# mascc end\n\nmodel = \"x\"\n"));
    let own = format!("[sandbox_workspace_write]\nnetwork_access = true\nwritable_roots = [{git_dir}]\n");
    fs::write(&config, &own).unwrap();
    let r = sb.mascc(&codex, &sb.main);
    assert_eq!(r.code, 0, "{}", r.stderr);
    assert_match(&r.stdout, "already there in 1 workspace");
    assert_no_match(&r.stdout, "did not change");
    assert_eq!(read(&config), own);
    // Uninstall gives back what the user had, whatever its shape.
    fs::remove_file(&config).unwrap();
    for mine in ["a = 1\n", "\n# c\n[t]\nx = 2\n", "no newline"] {
        fs::write(&config, mine).unwrap();
        assert_eq!(sb.mascc(&codex, &sb.main).code, 0);
        assert!(read(&config).starts_with(CODEX_HEAD), "{}", to_json(&json!(mine)));
        assert_eq!(sb.mascc(&argv![cmd::UNINSTALL, "--agent", "codex"], &sb.main).code, 0);
        let got = read(&config);
        assert_eq!(got.strip_prefix('\n').unwrap_or(&got), mine.strip_prefix('\n').unwrap_or(mine), "{}", to_json(&json!(mine)));
    }
}
