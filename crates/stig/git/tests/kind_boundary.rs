//! The boundary of the `git-worktree` kind: the logic crates (mascc-stig-live, mascc-stig-check,
//! mascc-stig-hooks, mascc-stig-server) reach a peer's content, the target and identity only through the kind
//! (mascc-stig-core's `WorkspaceKind`, mascc-stig-git's `kinds`). They contain no file read and no git command on a workspace's
//! locator, no call of the kind's own git helpers, and none of the interfaces the contract replaced. A grep over their
//! sources: a new direct read fails here, and must go through the kind instead.

use std::fs;
use std::path::{Path, PathBuf};

use regex::Regex;

/// Their directories under crates/stig (mascc-stig-live, mascc-stig-check, mascc-stig-hooks, mascc-stig-server).
const LOGIC_CRATES: [&str; 4] = ["live", "check", "hooks", "server"];

fn sources(dir: &Path, out: &mut Vec<PathBuf>) {
    for e in fs::read_dir(dir).unwrap() {
        let p = e.unwrap().path();
        if p.is_dir() {
            sources(&p, out);
        } else if p.extension().is_some_and(|x| x == "rs") {
            out.push(p);
        }
    }
}

/// Every line of the logic crates' sources (src/), with where it is; comments left out.
fn lines() -> Vec<(String, String)> {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let mut files = vec![];
    for c in LOGIC_CRATES {
        sources(&crates.join(c).join("src"), &mut files);
    }
    assert!(files.len() > 20, "the logic crates' sources: {files:?}");
    let mut out = vec![];
    for f in files {
        let text = fs::read_to_string(&f).unwrap();
        for (i, l) in text.lines().enumerate() {
            let code = l.trim_start();
            if code.starts_with("//") {
                continue;
            }
            out.push((format!("{}:{}", f.strip_prefix(crates).unwrap().display(), i + 1), l.to_string()));
        }
    }
    out
}

fn offending(re: &Regex) -> Vec<String> {
    lines().into_iter().filter(|(_, l)| re.is_match(l)).map(|(at, l)| format!("{at}: {}", l.trim())).collect()
}

#[test]
fn no_file_read_or_git_command_on_a_workspace_locator() {
    let re = Regex::new(
        r#"(fs::read|read_to_string|\bread_text\(|\bread_utf8\(|File::open|\bgit\(|\bgit_maybe\(|\bgit_bytes\(|\brev_parse\(|\brun_env\(|\bblob_at\(|Command::new\("git"\)).*(\.locator\b|\blocator\(\))"#,
    )
    .unwrap();
    let found = offending(&re);
    assert!(found.is_empty(), "read a workspace through its kind (mascc_stig_git::kinds::content), not directly:\n{}", found.join("\n"));
}

#[test]
fn no_git_worktree_helper_outside_the_kind() {
    // The kind's own git: its files, changes and hunks, its base, its list, its lock, `git worktree` itself.
    let re = Regex::new(
        r#"\b(worktree_changed_files|worktree_hunks|worktree_base|worktree_op|list_worktrees|worktree_changes|worktree_lock)\b|"worktree",\s*""#,
    )
    .unwrap();
    let found = offending(&re);
    assert!(found.is_empty(), "these belong to the git-worktree kind (mascc_stig_git::git_worktree):\n{}", found.join("\n"));
}

#[test]
fn none_of_the_replaced_interfaces() {
    // (`Where::WorkspaceId` is the wire's oneof variant, not the removed type.)
    let re = Regex::new(r"(^|[^:])\b(peer_source|PeerSource|PeerSources|ContentSource|TargetRef|LocalTargetRef|WorkspaceId)\b").unwrap();
    let found = offending(&re);
    assert!(found.is_empty(), "replaced by the workspace contract (mascc_stig_core::workspace):\n{}", found.join("\n"));
}

/// The test sees what it must: a line that reads a workspace's files directly is caught.
#[test]
fn the_pattern_catches_a_direct_read() {
    let re = Regex::new(r#"(fs::read|\bgit\().*(\.locator\b|\blocator\(\))"#).unwrap();
    assert!(re.is_match("    let t = std::fs::read(Path::new(&peer.workspace.locator).join(p));"));
    assert!(re.is_match(r#"    git(txn.locator(), &["diff", base]);"#));
    assert!(!re.is_match("    let c = kinds::content(&peer.workspace)?;"));
}
