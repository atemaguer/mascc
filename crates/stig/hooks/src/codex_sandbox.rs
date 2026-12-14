//! Codex's workspace-write sandbox and git worktrees. Codex lets a session write only in its
//! workspace (and /tmp), and keeps a workspace's own git directory read-only even inside a writable one: in a linked
//! workspace `git merge`, `git commit` and `git rebase` then fail. `mascc setup` adds the common dir and the workspace's
//! own git directory to the writable roots in each workspace's .codex/config.toml, in a marked block. The project's
//! writable_roots replace the user's, so the block repeats those.

use mascc_stig_core::json::quote;
use mascc_stig_git::git::git_maybe;
use regex::Regex;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

pub const CODEX_CONFIG: &str = ".codex/config.toml";

const BEGIN: &str = "# mascc: let git write here under Codex's workspace-write sandbox (mascc setup adds this; mascc uninstall removes it)";
const END: &str = "# mascc end";

/// The user's own setting outside mascc's block: a [sandbox_workspace_write] table, or a dotted key under it.
fn user_table() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?m)^[ \t]*(\[[ \t]*sandbox_workspace_write[ \t]*\]|sandbox_workspace_write[ \t]*[.=])").unwrap())
}

fn real(p: &str) -> String {
    fs::canonicalize(p).map(|r| r.to_string_lossy().into_owned()).unwrap_or_else(|_| p.to_string())
}

/// The git directories git writes to from this workspace: the common dir, and the workspace's own (the same in the main
/// workspace).
pub fn git_write_dirs(workspace_root: &Path) -> Vec<String> {
    let Some(out) = git_maybe(workspace_root, &["rev-parse", "--path-format=absolute", "--git-common-dir", "--absolute-git-dir"]) else { return vec![] };
    let mut dirs: Vec<String> = Vec::new();
    for l in out.split('\n').filter(|l| !l.is_empty()) {
        let r = real(l);
        if !dirs.contains(&r) {
            dirs.push(r);
        }
    }
    dirs
}

fn user_config() -> PathBuf {
    match std::env::var("CODEX_HOME").ok().filter(|v| !v.is_empty()) {
        Some(h) => PathBuf::from(h).join("config.toml"),
        None => PathBuf::from(std::env::var("HOME").ok().filter(|h| !h.is_empty()).unwrap_or_else(|| "/".into())).join(".codex").join("config.toml"),
    }
}

/// The writable roots the user set in Codex's user config (the project's list replaces them, so the block keeps them).
pub fn user_writable_roots() -> Vec<String> {
    let Ok(text) = fs::read_to_string(user_config()) else { return vec![] };
    static LIST: OnceLock<Regex> = OnceLock::new();
    static ITEM: OnceLock<Regex> = OnceLock::new();
    let list = LIST.get_or_init(|| Regex::new(r"(?m)^[ \t]*(?:sandbox_workspace_write[ \t]*\.[ \t]*)?writable_roots[ \t]*=[ \t]*\[([^\]]*)\]").unwrap());
    let item = ITEM.get_or_init(|| Regex::new(r#""((?:[^"\\]|\\.)*)"|'([^']*)'"#).unwrap());
    let Some(body) = list.captures(&text).and_then(|c| c.get(1)).map(|m| m.as_str().to_string()) else { return vec![] };
    item.captures_iter(&body)
        .filter_map(|c| match (c.get(1), c.get(2)) {
            (_, Some(single)) => Some(single.as_str().to_string()),
            (Some(double), None) => serde_json::from_str::<String>(&format!("\"{}\"", double.as_str())).ok(),
            _ => None,
        })
        .collect()
}

/// The block mascc writes: a top-level dotted key, so it stays outside the user's tables wherever they are.
pub fn sandbox_block(roots: &[String]) -> String {
    format!("{BEGIN}\nsandbox_workspace_write.writable_roots = [{}]\n{END}\n", roots.iter().map(|r| quote(r)).collect::<Vec<_>>().join(", "))
}

/// The text without mascc's block.
pub fn remove_sandbox_block(text: &str) -> String {
    let mut lines: Vec<&str> = text.split('\n').collect();
    let Some(start) = lines.iter().position(|l| *l == BEGIN) else { return text.to_string() };
    let Some(end) = lines.iter().skip(start).position(|l| *l == END).map(|p| p + start) else { return text.to_string() };
    let extra = usize::from(lines.get(end + 1) == Some(&"") && end + 1 < lines.len() - 1);
    lines.drain(start..end + 1 + extra);
    lines.join("\n")
}

/// The config text with mascc's block for these roots, at the top (top-level keys must come before any table). When
/// the user configures [sandbox_workspace_write] themselves, mascc doesn't edit it: the conflict says what to add,
/// unless every root is already there.
pub fn merge_sandbox_block(text: &str, roots: &[String]) -> (String, Option<String>) {
    let rest = remove_sandbox_block(text);
    if user_table().is_match(&rest) {
        let missing: Vec<String> = roots.iter().filter(|r| !rest.contains(&quote(r)) && !rest.contains(&format!("'{r}'"))).map(|r| quote(r)).collect();
        let conflict = (!missing.is_empty()).then(|| format!("it sets [sandbox_workspace_write] itself; add {} to its writable_roots", missing.join(", ")));
        return (text.to_string(), conflict);
    }
    let sep = if !rest.is_empty() && !rest.starts_with('\n') { "\n" } else { "" };
    (format!("{}{sep}{rest}", sandbox_block(roots)), None)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SandboxChange {
    Written,
    Unchanged,
    Skipped,
    Removed,
    Deleted,
    Absent,
}

#[derive(Debug, Clone)]
pub struct SandboxFileResult {
    pub file: PathBuf,
    pub change: SandboxChange,
    pub reason: Option<String>,
}

fn tracked(workspace_root: &Path) -> bool {
    git_maybe(workspace_root, &["ls-files", "--error-unmatch", "--", CODEX_CONFIG]).is_some()
}

/// Write mascc's block into a workspace's .codex/config.toml (idempotent).
pub fn install_codex_sandbox(workspace_root: &Path, dry_run: bool) -> io::Result<SandboxFileResult> {
    let file = workspace_root.join(CODEX_CONFIG);
    let dirs = git_write_dirs(workspace_root);
    let skipped = |reason: String| Ok(SandboxFileResult { file: file.clone(), change: SandboxChange::Skipped, reason: Some(reason) });
    if dirs.is_empty() {
        return skipped("not a git worktree".into());
    }
    if tracked(workspace_root) {
        return skipped(format!(
            "it is tracked by git, and these paths are this machine's; add {} to sandbox_workspace_write.writable_roots in {}",
            dirs.iter().map(|d| quote(d)).collect::<Vec<_>>().join(", "),
            user_config().display()
        ));
    }
    let mut roots = dirs;
    for r in user_writable_roots() {
        if !roots.contains(&r) {
            roots.push(r);
        }
    }
    let text = match fs::read(&file) {
        Ok(b) => String::from_utf8_lossy(&b).into_owned(),
        Err(e) if e.kind() == io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e),
    };
    let (merged, conflict) = merge_sandbox_block(&text, &roots);
    if let Some(c) = conflict {
        return skipped(c);
    }
    if merged == text {
        return Ok(SandboxFileResult { file, change: SandboxChange::Unchanged, reason: None });
    }
    if !dry_run {
        if let Some(d) = file.parent() {
            fs::create_dir_all(d)?;
        }
        fs::write(&file, merged)?;
    }
    Ok(SandboxFileResult { file, change: SandboxChange::Written, reason: None })
}

/// Remove mascc's block from a workspace's .codex/config.toml; the file goes too if nothing else is left.
pub fn uninstall_codex_sandbox(workspace_root: &Path, dry_run: bool) -> io::Result<SandboxFileResult> {
    let file = workspace_root.join(CODEX_CONFIG);
    let text = match fs::read(&file) {
        Ok(b) => String::from_utf8_lossy(&b).into_owned(),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(SandboxFileResult { file, change: SandboxChange::Absent, reason: None }),
        Err(e) => return Err(e),
    };
    let next = remove_sandbox_block(&text);
    if next == text {
        return Ok(SandboxFileResult { file, change: SandboxChange::Absent, reason: None });
    }
    let empty = mascc_stig_lang::js::trim(&next).is_empty();
    if !dry_run {
        if !empty {
            fs::write(&file, &next)?;
        } else {
            fs::remove_file(&file)?;
            if let Some(d) = file.parent() {
                let _ = fs::remove_dir(d); // .codex, if mascc's hooks.json is gone too
            }
        }
    }
    Ok(SandboxFileResult { file, change: if empty { SandboxChange::Deleted } else { SandboxChange::Removed }, reason: None })
}

/// Whether a workspace's .codex/config.toml has mascc's block (copied into new workspaces with the Codex hooks).
pub fn has_codex_sandbox(workspace_root: &Path) -> bool {
    fs::read_to_string(workspace_root.join(CODEX_CONFIG)).map(|t| t.split('\n').any(|l| l == BEGIN)).unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn block_round_trip() {
        let roots = vec!["/r/.git".to_string(), "/r/.git/worktrees/a".to_string()];
        let (t, c) = merge_sandbox_block("model = \"x\"\n", &roots);
        assert!(c.is_none());
        assert_eq!(t, format!("{}\nmodel = \"x\"\n", sandbox_block(&roots)));
        assert_eq!(merge_sandbox_block(&t, &roots).0, t);
        assert_eq!(remove_sandbox_block(&t), "model = \"x\"\n");
        assert_eq!(merge_sandbox_block("", &roots).0, sandbox_block(&roots));
        assert_eq!(remove_sandbox_block(&sandbox_block(&roots)), "");
    }

    #[test]
    fn user_table_is_not_edited() {
        let roots = vec!["/r/.git".to_string()];
        let text = "[sandbox_workspace_write]\nwritable_roots = [\"/x\"]\n";
        let (t, c) = merge_sandbox_block(text, &roots);
        assert_eq!(t, text);
        assert_eq!(c.unwrap(), "it sets [sandbox_workspace_write] itself; add \"/r/.git\" to its writable_roots");
        assert!(merge_sandbox_block("sandbox_workspace_write.writable_roots = ['/r/.git']\n", &roots).1.is_none());
    }
}
