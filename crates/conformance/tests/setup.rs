//! Conformance: setting a repository up, and what the hook does where mascc is not set up.

use std::fs;

use mascc_conformance::*;
use regex::Regex;
use serde_json::{json, Value};

/// The commands of one event's hooks in a hooks settings object.
fn commands(hooks: &Value, ev: &str) -> Vec<String> {
    hooks[ev]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|m| m["hooks"].as_array().cloned().unwrap_or_default())
        .filter_map(|h| h["command"].as_str().map(str::to_string))
        .collect()
}

// TS: 'setup --no-hooks enables the repository: status --json says so, and a store with the core tables exists'
#[test]
fn setup_no_hooks_enables_the_repository() {
    let sb = Sandbox::new();
    let st = sb.json(cmd::STATUS, &sb.main);
    assert_eq!(st["enabled"], true);
    let tables: Vec<String> =
        sb.sql("SELECT name FROM sqlite_master WHERE type = 'table'", &[]).iter().map(|t| t["name"].as_str().unwrap().to_string()).collect();
    for t in ["session", "txn", "call", "access", "notification"] {
        assert!(tables.iter().any(|x| x == t), "table {t} in {}", tables.join(", "));
    }
    // No agent hooks were written.
    for root in [sb.main.clone(), sb.wt("a"), sb.wt("b")] {
        assert!(!root.join(".claude").join("settings.local.json").exists());
    }
}

// TS: 'setup --agent claude-code writes hooks into every workspace; each runs `hook --agent claude-code`; status --json lists them'
#[test]
fn setup_agent_claude_code_writes_hooks_into_every_workspace() {
    let sb = Sandbox::with(RepoOptions::new().setup(&["--agent", "claude-code", "--no-git-hooks"]));
    let hook_cmd = Regex::new(&format!(r"\b{} --agent claude-code$", regex::escape(&cmd::HOOK.join(" ")))).unwrap();
    for root in [sb.main.clone(), sb.wt("a"), sb.wt("b")] {
        let file = root.join(".claude").join("settings.local.json");
        assert!(file.exists(), "{}", file.display());
        let settings: Value = serde_json::from_str(&fs::read_to_string(&file).unwrap()).unwrap();
        for ev in ["PreToolUse", "PostToolUse", "SessionStart", "SessionEnd"] {
            let cmds = commands(&settings["hooks"], ev);
            assert!(cmds.iter().any(|c| hook_cmd.is_match(c)), "{ev} in {}: {}", file.display(), cmds.join(" | "));
        }
    }
    let st = sb.json(cmd::STATUS, &sb.main);
    let mut installed: Vec<String> = st["hooks"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|h| h["agent"] == "claude-code" && h["events"].as_array().is_some_and(|e| !e.is_empty()))
        .map(|h| h["workspace_root"].as_str().unwrap().to_string())
        .collect();
    installed.sort();
    let mut want = vec![sb.main.s().to_string(), sb.wt("a").s().to_string(), sb.wt("b").s().to_string()];
    want.sort();
    assert_eq!(installed, want);
}

// TS: 'setup --agent codex --print prints Codex hooks that run `hook --agent codex`, and writes nothing'
#[test]
fn setup_agent_codex_print_prints_codex_hooks_and_writes_nothing() {
    let sb = Sandbox::with(RepoOptions::new().no_setup());
    let r = sb.mascc(&argv![cmd::SETUP, "--agent", "codex", "--print"], &sb.main);
    assert_eq!(r.code, 0, "{}", r.stderr);
    let json = &r.stdout[r.stdout.find('{').expect("JSON in the output")..];
    let settings: Value = serde_json::from_str(json).unwrap();
    let pre = commands(&settings["hooks"], "PreToolUse");
    let want = format!("{} --agent codex", cmd::HOOK.join(" "));
    assert!(pre.iter().any(|c| c.contains(&want)), "{}", pre.join(" | "));
    assert!(!sb.main.join(".codex").join("hooks.json").exists());
}

// TS: 'the hook never fails the agent: not set up, not a repository, or unparseable input → exit 0, no output'
#[test]
fn the_hook_never_fails_the_agent() {
    let sb = Sandbox::with(RepoOptions::new().no_setup());
    let a = ClaudeAgent::new(&sb, "sess-plain", sb.wt("a"));
    let r = a.read("README.md");
    let post = r.post.as_ref().unwrap();
    assert_eq!((r.pre.code, r.pre.stdout.as_str(), post.code, post.stdout.as_str()), (0, "", 0, ""));
    assert!(!sb.mascc_home.join("repos").exists(), "no store for a repository that is not set up");
    let outside = sb.hook(&json!({"session_id": "s", "cwd": sb.home.s(), "hook_event_name": "PreToolUse", "tool_name": "Read",
                                  "tool_input": {"file_path": "/x"}, "tool_use_id": "t1"}));
    assert_eq!((outside.code, outside.stdout.as_str()), (0, ""));
    sb.mascc(&argv![cmd::SETUP, "--no-hooks"], &sb.main);
    let garbage = sb.mascc_with(cmd::HOOK, sb.wt("a"), Some("{not json"), &[]);
    assert_eq!((garbage.code, garbage.stdout.as_str()), (0, ""));
}

// A new repository's first worker landed on main when its headless session ended, before the
// coordinator checked it. `mascc setup` says which landing mode is in effect and what it means; `--landing` sets it.
#[test]
fn setup_says_the_landing_mode_and_landing_manual_sets_it() {
    let sb = Sandbox::new();
    let r = sb.mascc(&argv!["setup", "--no-hooks"], &sb.main);
    assert_eq!(r.code, 0, "{}{}", r.stdout, r.stderr);
    let mode = |out: &str| out.lines().find(|l| l.starts_with("Landing: ")).map(str::to_string).unwrap_or_else(|| panic!("a Landing: line in {out}"));
    let policy = sb.json(&argv![cmd::POLICY, "show", "--json"], &sb.main);
    let now = policy["automation"]["landing"].as_str().unwrap().to_string();
    let line = mode(&r.stdout);
    assert!(line.starts_with(&format!("Landing: {now} (")), "{line}");
    if now == "on-done" {
        assert!(line.contains("committed work lands when its session ends; for a coordinator who lands, set automation.landing: manual"), "{line}");
    }

    let r = sb.mascc(&argv!["setup", "--no-hooks", "--landing", "manual"], &sb.main);
    assert_eq!(r.code, 0, "{}{}", r.stdout, r.stderr);
    assert!(r.stdout.contains("set automation.landing: manual in") || r.stdout.contains("automation.landing is already manual"), "{}", r.stdout);
    assert_eq!(mode(&r.stdout), "Landing: manual (the local policy): nothing lands until you (or your harness) run `mascc land` or the SDK's commit(); mascc tells the agents whether their committed work would land.");
    assert_eq!(sb.json(&argv![cmd::POLICY, "show", "--json"], &sb.main)["automation"]["landing"], "manual");
    // The local policy's other settings are kept; a second run changes nothing.
    let again = sb.mascc(&argv!["setup", "--no-hooks", "--landing=manual"], &sb.main);
    assert!(again.stdout.contains("automation.landing is already manual"), "{}", again.stdout);

    let bad = sb.mascc(&argv!["setup", "--landing", "sometimes"], &sb.main);
    assert_eq!(bad.code, 1);
    assert!(bad.stderr.contains("--landing must be one of on-done, on-turn, auto, manual"), "{}", bad.stderr);
}

// ---------------------------------------------------------------- the local exclude
// The files setup writes (.codex/hooks.json, .codex/config.toml, .mascc/policy.json) must not show as untracked files
// an agent could commit when the repository's .gitignore doesn't cover them. Setup puts the files it
// writes into the repository's local exclude (marked; shared by every worktree), not those git tracks or the
// repository already ignores; uninstall removes exactly those lines.

fn exclude_of(sb: &Sandbox) -> String {
    fs::read_to_string(sb.main.join(".git").join("info").join("exclude")).unwrap_or_default()
}

fn exclude_line(out: &str) -> Option<String> {
    out.lines().find(|l| l.starts_with("Local exclude (")).map(str::to_string)
}

fn assert_clean(sb: &Sandbox) {
    for root in [sb.main.clone(), sb.wt("a"), sb.wt("b")] {
        assert_eq!(git(&root, &["status", "--porcelain", "--untracked-files=all"]), "", "git status in {}", root.display());
    }
}

#[test]
fn setup_excludes_the_files_it_writes_in_a_fresh_repository_and_uninstall_removes_them() {
    let sb = Sandbox::with(RepoOptions::new().no_setup());
    let original = exclude_of(&sb);
    let r = sb.mascc(&argv![cmd::SETUP, "--agent", "all", "--no-git-hooks"], &sb.main);
    assert_eq!(r.code, 0, "{}{}", r.stdout, r.stderr);
    assert!(sb.main.join(".mascc/policy.json").exists() && sb.wt("a").join(".codex/config.toml").exists());
    let once = exclude_of(&sb);
    assert_eq!(
        once,
        format!(
            "{original}{}# mascc local hooks (claude-code)\n/.claude/settings.local.json\n# mascc local hooks (codex)\n/.codex/hooks.json\n# mascc local config (codex)\n/.codex/config.toml\n# mascc default policy\n/.mascc/policy.json\n",
            if original.is_empty() || original.ends_with('\n') { "" } else { "\n" }
        )
    );
    let line = exclude_line(&r.stdout).unwrap_or_else(|| panic!("a Local exclude line in {}", r.stdout));
    assert!(line.contains("added .claude/settings.local.json, .codex/hooks.json, .codex/config.toml, .mascc/policy.json"), "{line}");
    assert!(line.contains("`mascc uninstall` removes these lines"), "{line}");
    assert_clean(&sb);

    // Idempotent: a second run adds nothing, and says nothing about it.
    let again = sb.mascc(&argv![cmd::SETUP, "--agent", "all", "--no-git-hooks"], &sb.main);
    assert_eq!(again.code, 0, "{}", again.stderr);
    assert_eq!(exclude_of(&sb), once);
    assert_eq!(exclude_line(&again.stdout), None, "{}", again.stdout);

    // Uninstall removes exactly mascc's lines.
    let un = sb.mascc(&argv![cmd::UNINSTALL], &sb.main);
    assert_eq!(un.code, 0, "{}", un.stderr);
    assert!(un.stdout.contains("info/exclude: .claude/settings.local.json, .codex/hooks.json, .codex/config.toml, .mascc/policy.json"), "{}", un.stdout);
    assert_eq!(exclude_of(&sb), original);
}

#[test]
fn setup_adds_nothing_for_files_the_gitignore_already_covers() {
    let gitignore = ".codex/\n.mascc/\n.claude/settings.local.json\n";
    let files = [("README.md", "# demo\n"), (".gitignore", gitignore)];
    let sb = Sandbox::with(RepoOptions::new().files(&files).no_setup());
    let original = exclude_of(&sb);
    let r = sb.mascc(&argv![cmd::SETUP, "--agent", "all", "--no-git-hooks"], &sb.main);
    assert_eq!(r.code, 0, "{}{}", r.stdout, r.stderr);
    assert!(sb.main.join(".mascc/policy.json").exists());
    assert_eq!(exclude_of(&sb), original, "the exclude is unchanged");
    let line = exclude_line(&r.stdout).unwrap_or_else(|| panic!("a Local exclude line in {}", r.stdout));
    assert!(line.contains("not needed for .claude/settings.local.json, .codex/hooks.json, .codex/config.toml, .mascc/policy.json (the repository ignores them already)"), "{line}");
    assert!(!line.contains("added"), "{line}");
    assert_clean(&sb);
}

#[test]
fn setup_leaves_a_tracked_codex_config_alone() {
    let config = "model = \"o3\"\n";
    let files = [("README.md", "# demo\n"), (".codex/config.toml", config)];
    let sb = Sandbox::with(RepoOptions::new().files(&files).no_setup());
    let r = sb.mascc(&argv![cmd::SETUP, "--agent", "all", "--no-git-hooks"], &sb.main);
    assert_eq!(r.code, 0, "{}{}", r.stdout, r.stderr);
    let exclude = exclude_of(&sb);
    assert!(!exclude.contains(".codex/config.toml"), "no exclude for a tracked file:\n{exclude}");
    assert!(exclude.contains("# mascc local hooks (codex)\n/.codex/hooks.json\n"), "{exclude}");
    assert!(exclude.contains("# mascc default policy\n/.mascc/policy.json\n"), "{exclude}");
    let line = exclude_line(&r.stdout).unwrap_or_else(|| panic!("a Local exclude line in {}", r.stdout));
    assert!(line.contains("left out .codex/config.toml (git tracks them)"), "{line}");
    for root in [sb.main.clone(), sb.wt("a"), sb.wt("b")] {
        assert_eq!(fs::read_to_string(root.join(".codex/config.toml")).unwrap(), config, "the tracked file is untouched");
    }
    assert_clean(&sb);
}
