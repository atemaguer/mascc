//! Git hooks that run `mascc check --all --warn` after merges, rebases and commits, so
//! agents are warned about changes that only become visible through git (another agent's branch landing on the
//! target); and a post-checkout hook that runs `mascc worktree adopt` when git creates a workspace, so a workspace a
//! harness makes itself is recorded and gets the agent hooks. Installed into `<git-common-dir>/hooks/` (or
//! core.hooksPath with `--force`), which every git worktree shares, as a marked block that coexists with whatever else
//! the hook file does. A clone has a git directory of its own: it gets a copy of the blocks ([`copy_git_hooks`]).

use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use regex::Regex;
use serde::Serialize;

use crate::git::git_maybe;
use crate::gitinfo::resolve;

pub const GIT_HOOKS: [&str; 3] = ["post-merge", "post-rewrite", "post-commit"];
/// Installed by `mascc setup` (opt `checkout`): adopts each new workspace.
pub const CHECKOUT_HOOK: &str = "post-checkout";
/// The opt-in hook that publishes a branch's summary when it is pushed (`mascc setup --pre-push`).
pub const PUSH_HOOK: &str = "pre-push";
pub const BLOCK_START: &str = "# >>> mascc >>>";
pub const BLOCK_END: &str = "# <<< mascc <<<";

/// `'s'`, with embedded quotes escaped: a single shell word.
pub fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// How a hook invokes mascc: the running binary, quoted. (The TypeScript build writes `'<node>' --no-warnings
/// '<cli.js>'`; either works in the block, since the block runs whatever command line it names.)
pub fn default_invocation() -> String {
    let exe = std::env::current_exe().map(|p| p.to_string_lossy().into_owned()).unwrap_or_else(|_| "mascc".into());
    shell_quote(&exe)
}

/// The marked block. The check runs in the background and can never fail or slow the git operation. `invocation` is
/// the command line that runs mascc, already quoted ([`default_invocation`]). `--coalesce`: while one such check runs,
/// another hook's makes it run once more instead of starting a second (many commits at once don't pile up checks).
pub fn git_hook_block(invocation: &str) -> String {
    let cmd = format!("{invocation} check --all --warn --quiet --coalesce");
    [
        BLOCK_START.to_string(),
        "# Queue mascc warnings for agents affected by this change (mascc setup --git-hooks).".into(),
        // Git exports GIT_DIR & co. to hooks; mascc runs git in other workspaces, so drop them.
        format!("( unset GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE GIT_PREFIX; {cmd} >/dev/null 2>&1 || true ) </dev/null >/dev/null 2>&1 &"),
        BLOCK_END.into(),
    ]
    .join("\n")
}

/// The post-checkout block. Git runs post-checkout after `git worktree add` with the null commit as the previous HEAD
/// ($1); only then does mascc adopt the new workspace (the current directory). It runs in the foreground, since the
/// agent starts right after, but can never fail the checkout.
pub fn checkout_hook_block(invocation: &str) -> String {
    let cmd = format!("{invocation} worktree adopt --quiet");
    [
        BLOCK_START.to_string(),
        "# Record a new workspace and give it the agent hooks (mascc setup).".into(),
        format!(r#"case "$1" in *[!0]*) ;; *) ( unset GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE GIT_PREFIX; {cmd} ) </dev/null >/dev/null 2>&1 || true ;; esac"#),
        BLOCK_END.into(),
    ]
    .join("\n")
}

/// The pre-push block: publish the summary of each branch pushed (`mascc branch publish --hook`, which reads git's
/// lines on stdin). It never fails the push; mascc's own push of the summary skips hooks (`--no-verify`).
pub fn push_hook_block(invocation: &str) -> String {
    let cmd = format!("{invocation} branch publish --hook --remote \"$1\"");
    [
        BLOCK_START.to_string(),
        "# Publish this branch's summary for the other branches of the remote (mascc setup --pre-push).".into(),
        format!("( unset GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE GIT_PREFIX; {cmd} ) >/dev/null 2>&1 || true"),
        BLOCK_END.into(),
    ]
    .join("\n")
}

/// Install the pre-push hook ([`push_hook_block`]).
pub fn install_push_hook(dir: &Path, dry_run: bool, invocation: Option<&str>) -> io::Result<HookFileResult> {
    let invocation = invocation.map(str::to_string).unwrap_or_else(default_invocation);
    write_block(&dir.join(PUSH_HOOK), &push_hook_block(&invocation), dry_run)
}

/// Remove the mascc block (and the blank line put before it).
pub fn strip_block(text: &str) -> String {
    let mut out: Vec<&str> = Vec::new();
    let mut inside = false;
    for l in text.split('\n') {
        if !inside && l.trim() == BLOCK_START {
            inside = true;
            if out.last() == Some(&"") {
                out.pop();
            }
            continue;
        }
        if inside {
            if l.trim() == BLOCK_END {
                inside = false;
            }
            continue;
        }
        out.push(l);
    }
    let mut s = out.join("\n");
    if !s.is_empty() && !s.ends_with('\n') {
        s.push('\n');
    }
    s
}

/// Hook file text with exactly one current mascc block, the rest kept.
pub fn with_block(text: &str, block: &str) -> String {
    let rest = strip_block(text);
    let body = if rest.trim().is_empty() { "#!/bin/sh\n".to_string() } else { rest };
    format!("{body}\n{block}\n")
}

/// True if the text is nothing but a shebang (and blank lines).
fn only_shebang(text: &str) -> bool {
    let lines: Vec<&str> = text.split('\n').filter(|l| !l.trim().is_empty()).collect();
    lines.is_empty() || (lines.len() == 1 && lines[0].starts_with("#!"))
}

/// A shebang shell can be appended to: none, or a POSIX-ish shell.
fn shell_compatible(text: &str) -> bool {
    let first = text.split('\n').next().unwrap_or("");
    if !first.starts_with("#!") {
        return true;
    }
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\b(sh|bash|dash|zsh|ksh)\b").unwrap()).is_match(first)
}

/// Where the hooks go.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HooksDir {
    pub dir: PathBuf,
    /// core.hooksPath, when set (its value, resolved).
    pub hooks_path: Option<PathBuf>,
}

/// Where the hooks go: `<common_dir>/hooks`, unless core.hooksPath redirects them.
pub fn hooks_dir(workspace_root: impl AsRef<Path>, common_dir: impl AsRef<Path>) -> HooksDir {
    let root = workspace_root.as_ref();
    let configured = git_maybe(root, &["config", "--get", "core.hooksPath"]).map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
    let Some(configured) = configured else { return HooksDir { dir: common_dir.as_ref().join("hooks"), hooks_path: None } };
    let expanded = match configured.strip_prefix("~/") {
        Some(rest) => Path::new(&std::env::var("HOME").unwrap_or_default()).join(rest),
        None => PathBuf::from(&configured),
    };
    let abs = resolve(root.join(expanded));
    HooksDir { dir: abs.clone(), hooks_path: Some(abs) }
}

/// Where `mascc setup` writes the git hooks: the hooks directory, unless core.hooksPath is set and `force` is not
/// (another tool, husky or lefthook, manages that directory): then `Err(hooks_path)`.
pub fn install_dir(hd: &HooksDir, force: bool) -> Result<PathBuf, PathBuf> {
    match &hd.hooks_path {
        Some(p) if !force => Err(p.clone()),
        _ => Ok(hd.dir.clone()),
    }
}

/// The directories `mascc uninstall` cleans: the common dir's hooks and, if core.hooksPath is set, that one too.
pub fn uninstall_dirs(hd: &HooksDir, common_dir: impl AsRef<Path>) -> Vec<PathBuf> {
    let own = common_dir.as_ref().join("hooks");
    if hd.dir == own {
        vec![own]
    } else {
        vec![own, hd.dir.clone()]
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum HookChange {
    Installed,
    Updated,
    Unchanged,
    Removed,
    Deleted,
    Absent,
    Skipped,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HookFileResult {
    pub file: PathBuf,
    pub change: HookChange,
    /// Why a file was skipped.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Options for [`install_git_hooks`].
#[derive(Debug, Clone, Default)]
pub struct InstallOpts {
    pub dry_run: bool,
    /// The command line that runs mascc (default: [`default_invocation`]).
    pub invocation: Option<String>,
    /// Also the post-checkout hook (`mascc setup` without flags).
    pub checkout: bool,
}

fn read_opt(file: &Path) -> Option<String> {
    fs::read(file).ok().map(|b| String::from_utf8_lossy(&b).into_owned())
}

/// Install the hooks: [`GIT_HOOKS`], and with `checkout` the post-checkout hook too.
pub fn install_git_hooks(dir: &Path, opts: &InstallOpts) -> io::Result<Vec<HookFileResult>> {
    let invocation = opts.invocation.clone().unwrap_or_else(default_invocation);
    let mut names: Vec<&str> = GIT_HOOKS.to_vec();
    if opts.checkout {
        names.push(CHECKOUT_HOOK);
    }
    let mut out = Vec::new();
    for name in names {
        let block = if name == CHECKOUT_HOOK { checkout_hook_block(&invocation) } else { git_hook_block(&invocation) };
        out.push(write_block(&dir.join(name), &block, opts.dry_run)?);
    }
    Ok(out)
}

/// The mascc block of a hook file's text, as it is written there.
pub fn block_of(text: &str) -> Option<String> {
    let start = text.find(BLOCK_START)?;
    let end = start + text[start..].find(BLOCK_END)? + BLOCK_END.len();
    Some(text[start..end].to_string())
}

/// Whether the hooks directory `dir` has mascc's check in its post-commit hook (`mascc setup` installed the git hooks).
pub fn has_git_hooks(dir: &Path) -> bool {
    read_opt(&dir.join("post-commit")).is_some_and(|t| t.contains(BLOCK_START))
}

/// Give a clone the git hooks of its coordinator's checkout: for each of [`GIT_HOOKS`] whose file in `from` (the
/// checkout's hooks directory) has the mascc block, the same block in the file of that name in `to` (the clone's),
/// the rest of that file kept. The block runs the same mascc as the checkout's; in a clone, `check --coalesce`
/// publishes the clone's state before it checks (spec/hooks.md). Nothing in `from`: nothing installed (`mascc setup`
/// installed no git hooks). Not the post-checkout hook: a clone's own worktrees are not workspaces mascc adopts.
pub fn copy_git_hooks(from: &Path, to: &Path) -> io::Result<Vec<HookFileResult>> {
    let mut out = Vec::new();
    for name in GIT_HOOKS {
        let Some(block) = read_opt(&from.join(name)).as_deref().and_then(block_of) else { continue };
        out.push(write_block(&to.join(name), &block, false)?);
    }
    Ok(out)
}

/// The hooks directory of the clone at `clone_root` that mascc may write: its own, `<git dir>/hooks`. None when
/// core.hooksPath redirects it (`Err`: another tool manages that directory; `Ok(None)`: it is `shared`, the
/// coordinator's own, which has the blocks already).
pub fn clone_hooks_dir(clone_root: &Path, shared: Option<&Path>) -> Result<Option<PathBuf>, PathBuf> {
    let Some(repo) = crate::gitinfo::find_repo(clone_root) else { return Ok(None) };
    let hd = hooks_dir(clone_root, &repo.common_dir);
    match &hd.hooks_path {
        Some(p) if shared.is_some_and(|s| resolve(s) == *p) => Ok(None),
        Some(p) => Err(p.clone()),
        None => Ok(Some(hd.dir)),
    }
}

/// Write `block` into the hook file `file` (made executable), unless it is not a shell script.
fn write_block(file: &Path, block: &str, dry_run: bool) -> io::Result<HookFileResult> {
    let file = file.to_path_buf();
    let text = read_opt(&file);
    if let Some(t) = &text {
        if !shell_compatible(t) {
            let first = t.split('\n').next().unwrap_or("");
            return Ok(HookFileResult { file, change: HookChange::Skipped, reason: Some(format!("not a shell script ({first}); add the mascc block by hand")) });
        }
    }
    let next = with_block(text.as_deref().unwrap_or(""), block);
    let mode = if text.is_some() { fs::metadata(&file)?.permissions().mode() } else { 0 };
    if text.as_deref() == Some(next.as_str()) && mode & 0o111 == 0o111 {
        return Ok(HookFileResult { file, change: HookChange::Unchanged, reason: None });
    }
    let change = match &text {
        Some(t) if t.contains(BLOCK_START) => HookChange::Updated,
        _ => HookChange::Installed,
    };
    if !dry_run {
        if let Some(dir) = file.parent() {
            fs::create_dir_all(dir)?;
        }
        if text.as_deref() != Some(next.as_str()) {
            fs::write(&file, &next)?;
        }
        fs::set_permissions(&file, fs::Permissions::from_mode((mode & 0o7777) | 0o755))?;
    }
    Ok(HookFileResult { file, change, reason: None })
}

/// Remove the mascc block from each hook file; a file left with only a shebang is deleted.
pub fn uninstall_git_hooks(dir: &Path, dry_run: bool) -> io::Result<Vec<HookFileResult>> {
    let mut out = Vec::new();
    for name in GIT_HOOKS.iter().copied().chain([CHECKOUT_HOOK, PUSH_HOOK]) {
        let file = dir.join(name);
        let Some(text) = read_opt(&file) else {
            if name != CHECKOUT_HOOK && name != PUSH_HOOK {
                out.push(HookFileResult { file, change: HookChange::Absent, reason: None });
            }
            continue;
        };
        if !text.contains(BLOCK_START) {
            if name != PUSH_HOOK {
                out.push(HookFileResult { file, change: HookChange::Absent, reason: None });
            }
            continue;
        }
        let rest = strip_block(&text);
        let del = only_shebang(&rest);
        out.push(HookFileResult { file: file.clone(), change: if del { HookChange::Deleted } else { HookChange::Removed }, reason: None });
        if dry_run {
            continue;
        }
        if del {
            fs::remove_file(&file)?;
        } else {
            fs::write(&file, rest)?;
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn count(s: &str, sub: &str) -> usize {
        s.matches(sub).count()
    }

    #[test]
    fn the_block_runs_check_in_the_background_and_never_fails() {
        let block = git_hook_block("'/opt/mascc/bin/mascc'");
        assert!(block.starts_with(BLOCK_START));
        assert!(block.ends_with(BLOCK_END));
        assert!(block.contains("'/opt/mascc/bin/mascc' check --all --warn --quiet --coalesce >/dev/null 2>&1 || true"));
        assert!(Regex::new(r"(?m)\) </dev/null >/dev/null 2>&1 &$").unwrap().is_match(&block));
    }

    #[test]
    fn with_block_strip_block_round_trip_and_stay_idempotent() {
        let block = git_hook_block("'/opt/mascc/bin/mascc'");
        let orig = "#!/bin/bash\necho hi\n";
        let once = with_block(orig, &block);
        assert_eq!(with_block(&once, &block), once);
        assert_eq!(count(&once, BLOCK_START), 1);
        assert_eq!(strip_block(&once), orig);
        assert_eq!(with_block("", &block), format!("#!/bin/sh\n\n{block}\n"));
    }

    #[test]
    fn push_block_publishes_with_gits_stdin_and_never_fails() {
        let b = push_hook_block("'m'");
        assert!(b.contains(r#"( unset GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE GIT_PREFIX; 'm' branch publish --hook --remote "$1" ) >/dev/null 2>&1 || true"#));
        assert!(!b.contains("</dev/null"), "git's lines reach mascc on stdin");
    }

    #[test]
    fn checkout_block_adopts_only_after_workspace_add() {
        let b = checkout_hook_block("'m'");
        assert!(b.contains(r#"case "$1" in *[!0]*) ;; *) ( unset GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE GIT_PREFIX; 'm' worktree adopt --quiet ) </dev/null >/dev/null 2>&1 || true ;; esac"#));
    }

    #[test]
    fn a_clone_gets_the_checkouts_blocks_as_they_are_and_keeps_its_own_hooks() {
        let dir = tempfile::tempdir().unwrap();
        let (from, to) = (dir.path().join("from"), dir.path().join("to"));
        assert!(copy_git_hooks(&from, &to).unwrap().is_empty(), "no git hooks in the checkout: none in the clone");
        assert!(!has_git_hooks(&from));
        install_git_hooks(&from, &InstallOpts { invocation: Some("'/x/mascc'".into()), checkout: true, ..Default::default() }).unwrap();
        assert!(has_git_hooks(&from));
        fs::create_dir_all(&to).unwrap();
        fs::write(to.join("post-commit"), "#!/bin/sh\necho mine\n").unwrap();
        let r = copy_git_hooks(&from, &to).unwrap();
        assert_eq!(r.iter().map(|r| r.change).collect::<Vec<_>>(), vec![HookChange::Installed; 3]);
        assert!(!to.join(CHECKOUT_HOOK).exists(), "no post-checkout in a clone");
        let mine = fs::read_to_string(to.join("post-commit")).unwrap();
        assert!(mine.starts_with("#!/bin/sh\necho mine\n"));
        assert_eq!(block_of(&mine), Some(git_hook_block("'/x/mascc'")));
        assert_eq!(fs::metadata(to.join("post-merge")).unwrap().permissions().mode() & 0o755, 0o755);
        assert!(copy_git_hooks(&from, &to).unwrap().iter().all(|r| r.change == HookChange::Unchanged));
        assert_eq!(block_of("#!/bin/sh\n"), None);
    }

    #[test]
    fn shell_quote_escapes_quotes() {
        assert_eq!(shell_quote("a'b c"), r"'a'\''b c'");
    }

    #[test]
    fn install_update_skip_and_uninstall() {
        let dir = tempfile::tempdir().unwrap();
        let hooks = dir.path().join("hooks");
        let o = InstallOpts { invocation: Some("'m'".into()), checkout: true, ..Default::default() };
        // An existing user hook, a non-shell hook.
        fs::create_dir_all(&hooks).unwrap();
        fs::write(hooks.join("post-commit"), "#!/bin/sh\necho mine\n").unwrap();
        fs::write(hooks.join("post-merge"), "#!/usr/bin/env python3\nprint(1)\n").unwrap();
        let dry = install_git_hooks(&hooks, &InstallOpts { dry_run: true, ..o.clone() }).unwrap();
        assert!(!hooks.join("post-rewrite").exists(), "dry run writes nothing");
        assert_eq!(dry.iter().map(|r| r.change).collect::<Vec<_>>(), vec![HookChange::Skipped, HookChange::Installed, HookChange::Installed, HookChange::Installed]);
        let r = install_git_hooks(&hooks, &o).unwrap();
        assert_eq!(r[0].reason.as_deref(), Some("not a shell script (#!/usr/bin/env python3); add the mascc block by hand"));
        let mine = fs::read_to_string(hooks.join("post-commit")).unwrap();
        assert!(mine.starts_with("#!/bin/sh\necho mine\n\n# >>> mascc >>>"));
        let mode = fs::metadata(hooks.join("post-rewrite")).unwrap().permissions().mode();
        assert_eq!(mode & 0o755, 0o755);
        let again = install_git_hooks(&hooks, &o).unwrap();
        assert!(again[1..].iter().all(|r| r.change == HookChange::Unchanged));
        let other = install_git_hooks(&hooks, &InstallOpts { invocation: Some("'n'".into()), ..o.clone() }).unwrap();
        assert!(other[1..].iter().all(|r| r.change == HookChange::Updated));

        let u = uninstall_git_hooks(&hooks, false).unwrap();
        assert_eq!(u.iter().map(|r| r.change).collect::<Vec<_>>(), vec![HookChange::Absent, HookChange::Deleted, HookChange::Removed, HookChange::Deleted]);
        assert_eq!(fs::read_to_string(hooks.join("post-commit")).unwrap(), "#!/bin/sh\necho mine\n");
        assert!(!hooks.join("post-rewrite").exists());
        let u = uninstall_git_hooks(&hooks, false).unwrap();
        // post-checkout absent is not reported.
        assert_eq!(u.len(), 3);
    }
}
