//! Per-worktree hook files are local configuration, not an agent's uncommitted work.

use std::fs;
use std::io;
use std::path::Path;

use crate::git::git_maybe;

/// The agents mascc installs hooks for, by their policy/CLI name.
pub const AGENTS: [&str; 2] = ["claude-code", "codex"];

/// The per-worktree hook file of an agent (`claude-code`, `codex`).
pub fn hook_file(agent: &str) -> Option<&'static str> {
    match agent {
        "claude-code" => Some(".claude/settings.local.json"),
        "codex" => Some(".codex/hooks.json"),
        _ => None,
    }
}

/// Per-worktree configuration mascc writes besides the hooks: Codex's sandbox block (codex-sandbox.ts).
pub fn config_file(agent: &str) -> Option<&'static str> {
    match agent {
        "codex" => Some(".codex/config.toml"),
        _ => None,
    }
}

fn is_local_file(rel: &str) -> bool {
    AGENTS.iter().any(|a| hook_file(a) == Some(rel) || config_file(a) == Some(rel))
}

/// Porcelain status without untracked local hook files. Tracked files always count; None means git failed.
pub fn worktree_changes(root: impl AsRef<Path>) -> Option<String> {
    // Expand untracked directories so a hook file cannot hide another file next to it. Without optional locks: it
    // may run while the workspace's own agent runs git there (a clone's background process), and must not take its
    // index.lock to refresh the index.
    let status = git_maybe(root, &["--no-optional-locks", "status", "--porcelain", "--untracked-files=all"])?;
    Some(
        status
            .split('\n')
            .filter(|line| !(line.is_empty() || (line.starts_with("?? ") && is_local_file(&line[3..]))))
            .collect::<Vec<_>>()
            .join("\n"),
    )
}

/// The repository policy `mascc setup` writes when the repository has none (the main checkout's).
pub const POLICY_FILE: &str = ".mascc/policy.json";

/// Which local files [`update_local_excludes`] covers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExcludeKind {
    /// The agents' per-workspace hook files.
    Hooks,
    /// Per-workspace configuration besides the hooks (Codex's `.codex/config.toml`).
    Config,
    /// The default policy setup writes ([`POLICY_FILE`]), whatever the agents.
    Policy,
}

/// What [`update_local_excludes`] did, or found, for one file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExcludeState {
    /// The marked entry was added.
    Added,
    /// The marked entry (or a bare entry of the same path) was already there.
    Present,
    /// Not added: the repository already ignores the file (its .gitignore, a global excludes file, another rule).
    Ignored,
    /// Not added: git tracks the file in one of the workspaces checked; an exclude would hide nothing and mislead.
    Tracked,
    /// The marked entry was removed.
    Removed,
}

/// One file of [`update_local_excludes`]: its path (relative to a workspace root) and what happened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExcludeResult {
    pub rel: &'static str,
    pub state: ExcludeState,
}

/// The `(path, marker comment)` entries of `kinds` for `agents`, in order, each once.
fn exclude_entries(agents: &[&str], kinds: &[ExcludeKind]) -> Vec<(&'static str, String)> {
    let mut entries: Vec<(&'static str, String)> = Vec::new();
    for agent in agents {
        if kinds.contains(&ExcludeKind::Hooks) {
            if let Some(rel) = hook_file(agent) {
                entries.push((rel, format!("# mascc local hooks ({agent})")));
            }
        }
        if kinds.contains(&ExcludeKind::Config) {
            if let Some(rel) = config_file(agent) {
                entries.push((rel, format!("# mascc local config ({agent})")));
            }
        }
    }
    if kinds.contains(&ExcludeKind::Policy) {
        entries.push((POLICY_FILE, "# mascc default policy".to_string()));
    }
    entries
}

/// Of `rels`, those git tracks in any of `roots` (each workspace's index).
fn tracked_in(roots: &[&Path], rels: &[&str]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for root in roots {
        let mut args = vec!["ls-files", "--"];
        args.extend(rels);
        for l in git_maybe(root, &args).unwrap_or_default().lines() {
            if !l.is_empty() && !out.iter().any(|o| o == l) {
                out.push(l.to_string());
            }
        }
    }
    out
}

/// Of `rels`, those the ignore rules seen from the first of `roots` match (.gitignore files, info/exclude, the global
/// excludes file). A git failure counts as nothing ignored, so the entry is added.
fn ignored_in(roots: &[&Path], rels: &[&str]) -> Vec<String> {
    let Some(root) = roots.first() else { return vec![] };
    let mut args = vec!["check-ignore", "--no-index", "--"];
    args.extend(rels);
    git_maybe(root, &args).unwrap_or_default().lines().filter(|l| !l.is_empty()).map(str::to_string).collect()
}

/// Add or remove only mascc's marked entries in `<common_dir>/info/exclude` (shared by every worktree), preserving
/// other rules (including legacy bare entries). When adding, a file git tracks in one of `roots`, or that the
/// repository already ignores, gets no entry (`roots` empty: no check). Idempotent; says what it did per file.
pub fn update_local_excludes(common_dir: impl AsRef<Path>, roots: &[&Path], agents: &[&str], remove: bool, kinds: &[ExcludeKind]) -> io::Result<Vec<ExcludeResult>> {
    let file = common_dir.as_ref().join("info").join("exclude");
    let text = match fs::read_to_string(&file) {
        Ok(t) => t,
        Err(e) if e.kind() == io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e),
    };
    let entries = exclude_entries(agents, kinds);
    let present = |text: &str, rel: &str| {
        let anchored = format!("/{rel}");
        text.split('\n').any(|l| l.trim() == rel || l.trim() == anchored)
    };
    // Only files not listed yet are checked against git: a second run makes no git call.
    let missing: Vec<&str> = if remove { vec![] } else { entries.iter().map(|(rel, _)| *rel).filter(|rel| !present(&text, rel)).collect() };
    let (tracked, ignored) = if missing.is_empty() { (vec![], vec![]) } else { (tracked_in(roots, &missing), ignored_in(roots, &missing)) };
    let mut results = Vec::new();
    let mut next = text.clone();
    for (rel, comment) in entries {
        let anchored = format!("/{rel}");
        if remove {
            let mut lines: Vec<&str> = next.split('\n').collect();
            if let Some(i) = (0..lines.len()).find(|&i| lines[i] == comment && lines.get(i + 1) == Some(&anchored.as_str())) {
                lines.drain(i..i + 2);
                results.push(ExcludeResult { rel, state: ExcludeState::Removed });
            }
            next = lines.join("\n");
            continue;
        }
        let state = if present(&next, rel) {
            ExcludeState::Present
        } else if tracked.iter().any(|t| t == rel) {
            ExcludeState::Tracked
        } else if ignored.iter().any(|t| t == rel) {
            ExcludeState::Ignored
        } else {
            if !next.is_empty() && !next.ends_with('\n') {
                next.push('\n');
            }
            next.push_str(&format!("{comment}\n{anchored}\n"));
            ExcludeState::Added
        };
        results.push(ExcludeResult { rel, state });
    }
    if next != text {
        if let Some(dir) = file.parent() {
            fs::create_dir_all(dir)?;
        }
        fs::write(&file, next)?;
    }
    Ok(results)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn excludes_are_added_once_and_removed_without_touching_other_rules() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("info/exclude");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, "# my rules\nnotes.txt").unwrap();
        let both = [ExcludeKind::Hooks, ExcludeKind::Config];
        update_local_excludes(dir.path(), &[], &["claude-code", "codex"], false, &both).unwrap();
        let once = fs::read_to_string(&file).unwrap();
        assert_eq!(
            once,
            "# my rules\nnotes.txt\n# mascc local hooks (claude-code)\n/.claude/settings.local.json\n# mascc local hooks (codex)\n/.codex/hooks.json\n# mascc local config (codex)\n/.codex/config.toml\n"
        );
        update_local_excludes(dir.path(), &[], &["claude-code", "codex"], false, &both).unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), once);
        update_local_excludes(dir.path(), &[], &["codex"], true, &[ExcludeKind::Hooks]).unwrap();
        assert_eq!(
            fs::read_to_string(&file).unwrap(),
            "# my rules\nnotes.txt\n# mascc local hooks (claude-code)\n/.claude/settings.local.json\n# mascc local config (codex)\n/.codex/config.toml\n"
        );
    }

    #[test]
    fn a_legacy_bare_entry_counts_as_present() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("info")).unwrap();
        fs::write(dir.path().join("info/exclude"), ".claude/settings.local.json\n").unwrap();
        update_local_excludes(dir.path(), &[], &["claude-code"], false, &[ExcludeKind::Hooks]).unwrap();
        assert_eq!(fs::read_to_string(dir.path().join("info/exclude")).unwrap(), ".claude/settings.local.json\n");
    }

    #[test]
    fn no_entry_for_a_tracked_or_ignored_file_and_removal_takes_only_marked_lines() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let run = |args: &[&str]| assert!(std::process::Command::new("git").args(args).current_dir(root).output().unwrap().status.success(), "git {args:?}");
        run(&["init", "-q"]);
        fs::create_dir_all(root.join(".codex")).unwrap();
        fs::write(root.join(".codex/config.toml"), "model = \"x\"\n").unwrap();
        fs::write(root.join(".gitignore"), ".mascc/\n").unwrap();
        run(&["add", ".codex/config.toml", ".gitignore"]);
        let common = root.join(".git");
        let all = [ExcludeKind::Hooks, ExcludeKind::Config, ExcludeKind::Policy];
        let states = |r: Vec<ExcludeResult>| r.into_iter().map(|r| (r.rel, r.state)).collect::<Vec<_>>();
        let first = update_local_excludes(&common, &[root], &["codex"], false, &all).unwrap();
        assert_eq!(
            states(first),
            [(".codex/hooks.json", ExcludeState::Added), (".codex/config.toml", ExcludeState::Tracked), (POLICY_FILE, ExcludeState::Ignored)]
        );
        let text = fs::read_to_string(common.join("info/exclude")).unwrap();
        assert!(text.ends_with("# mascc local hooks (codex)\n/.codex/hooks.json\n"), "{text}");
        assert!(!text.contains("config.toml") && !text.contains("policy.json"), "{text}");
        let again = update_local_excludes(&common, &[root], &["codex"], false, &all).unwrap();
        assert_eq!(states(again)[0], (".codex/hooks.json", ExcludeState::Present));
        let removed = update_local_excludes(&common, &[], &["codex"], true, &all).unwrap();
        assert_eq!(states(removed), [(".codex/hooks.json", ExcludeState::Removed)]);
        assert!(!fs::read_to_string(common.join("info/exclude")).unwrap().contains("mascc"));
    }
}
