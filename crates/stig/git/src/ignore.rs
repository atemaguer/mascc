//! Which files git ignores in a workspace (`git check-ignore`: a tracked file never is, also under an ignored
//! directory). Build output (target/, node_modules/, dist/) is nobody's uncommitted work: the isolation and live
//! warning rules skip it.
//!
//! A `git check-ignore` costs a process (10 to 30 ms under load), and the hook's time budget is tight: answers are
//! cached per workspace and path, in the process (a `mascc serve` keeps them across hook events), and dropped when
//! what decides them changes: the workspace's root `.gitignore`, the `.gitignore` of each directory above the path,
//! the repository's `info/exclude`, the user's global excludes file, and the workspace's index (what is tracked).

use crate::gitinfo;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

/// A file's identity and version as the cache sees it (None: it doesn't exist).
type Stamp = Option<(i64, i64, u64, mascc_stig_core::fsid::FileId)>;

fn stamp(p: &Path) -> Stamp {
    fs::metadata(p).ok().map(|m| (m.mtime(), m.mtime_nsec(), m.len(), mascc_stig_core::fsid::of(p, &m)))
}

/// Paths kept per workspace before the cache of that workspace starts over.
const MAX_PATHS: usize = 4096;

struct Workspace {
    /// The files that decide for every path of the workspace.
    files: Vec<PathBuf>,
    stamps: Vec<Stamp>,
    /// rel path → (the stamps of the `.gitignore` files of its directories, ignored).
    paths: HashMap<String, (Vec<Stamp>, bool)>,
}

fn cache() -> &'static Mutex<HashMap<String, Workspace>> {
    static C: OnceLock<Mutex<HashMap<String, Workspace>>> = OnceLock::new();
    C.get_or_init(|| Mutex::new(HashMap::new()))
}

/// The user's global excludes file where git looks by default (`core.excludesFile` set elsewhere is not watched).
fn global_excludes() -> Option<PathBuf> {
    match std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        Some(x) => Some(PathBuf::from(x).join("git/ignore")),
        None => std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config/git/ignore")),
    }
}

fn workspace_files(root: &str) -> Vec<PathBuf> {
    let mut files = vec![Path::new(root).join(".gitignore")];
    if let Some(info) = gitinfo::find_repo(root) {
        files.push(info.common_dir.join("info/exclude"));
        files.push(info.git_dir.join("index"));
    }
    files.extend(global_excludes());
    files
}

/// The `.gitignore` files of the directories above `rel` (below the root, whose file is the workspace's).
fn dir_files(root: &str, rel: &str) -> Vec<PathBuf> {
    let parts: Vec<&str> = rel.trim_end_matches('/').split('/').collect();
    let mut out = vec![];
    let mut dir = PathBuf::from(root);
    for p in &parts[..parts.len().saturating_sub(1)] {
        dir.push(p);
        out.push(dir.join(".gitignore"));
    }
    out
}

/// A path git could be asked about: relative, inside the workspace, not git's own.
fn askable(rel: &str) -> bool {
    !rel.is_empty() && rel != "." && !rel.starts_with('/') && !rel.starts_with("../") && rel != ".." && !rel.split('/').any(|c| c == ".." || c == ".git")
}

/// Does git ignore `rel` (relative to the workspace root `root`; a directory may end with `/`)? False when git can't
/// tell (no repository there, git failing): the warning is kept.
pub fn ignored(root: &str, rel: &str) -> bool {
    ignored_among(root, &[rel]).contains(rel)
}

/// The paths among `rels` that git ignores in the workspace at `root`: one `git check-ignore` for those not cached.
pub fn ignored_among<S: AsRef<str>>(root: &str, rels: &[S]) -> HashSet<String> {
    let root = root.trim_end_matches('/');
    let rels: Vec<&str> = rels.iter().map(AsRef::as_ref).filter(|r| askable(r)).collect();
    let mut out = HashSet::new();
    if rels.is_empty() || root.is_empty() {
        return out;
    }
    let mut misses: Vec<(&str, Vec<Stamp>)> = vec![];
    {
        let mut c = cache().lock().unwrap_or_else(|e| e.into_inner());
        let ws = c.entry(root.to_string()).or_insert_with(|| {
            let files = workspace_files(root);
            Workspace { stamps: files.iter().map(|f| stamp(f)).collect(), files, paths: HashMap::new() }
        });
        let now: Vec<Stamp> = ws.files.iter().map(|f| stamp(f)).collect();
        if now != ws.stamps || ws.paths.len() > MAX_PATHS {
            ws.stamps = now;
            ws.paths.clear();
        }
        for rel in rels {
            let dirs: Vec<Stamp> = dir_files(root, rel).iter().map(|f| stamp(f)).collect();
            match ws.paths.get(rel) {
                Some((s, ig)) if *s == dirs => {
                    if *ig {
                        out.insert(rel.to_string());
                    }
                }
                _ => {
                    if !misses.iter().any(|(r, _)| *r == rel) {
                        misses.push((rel, dirs));
                    }
                }
            }
        }
    }
    if misses.is_empty() {
        return out;
    }
    let Some(found) = check_ignore(root, misses.iter().map(|(r, _)| *r)) else { return out };
    let mut c = cache().lock().unwrap_or_else(|e| e.into_inner());
    let mut ws = c.get_mut(root);
    for (rel, dirs) in misses {
        let ig = found.contains(rel);
        if ig {
            out.insert(rel.to_string());
        }
        if let Some(ws) = ws.as_mut() {
            ws.paths.insert(rel.to_string(), (dirs, ig));
        }
    }
    out
}

/// `git check-ignore -z` for `rels` in `root`: the ignored ones, or None when git fails (exit 128: no repository).
fn check_ignore<'a>(root: &str, rels: impl Iterator<Item = &'a str>) -> Option<HashSet<String>> {
    if !Path::new(root).is_dir() {
        return None;
    }
    let mut input: Vec<u8> = vec![];
    for r in rels {
        input.extend_from_slice(r.as_bytes());
        input.push(0);
    }
    let o = crate::git::RunOpts { input: Some(&input), ..Default::default() };
    match crate::git::run(root, &["check-ignore", "-z", "--stdin"], &o) {
        Ok(r) if r.code == 0 => Some(r.out.split('\0').filter(|e| !e.is_empty()).map(str::to_string).collect()),
        Ok(r) if r.code == 1 => Some(HashSet::new()),
        _ => None,
    }
}

/// Forget every cached answer (tests).
pub fn clear() {
    cache().lock().unwrap_or_else(|e| e.into_inner()).clear();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn git(dir: &Path, args: &[&str]) {
        let ok = Command::new("git").args(args).current_dir(dir).env("GIT_CONFIG_GLOBAL", "/dev/null").status().unwrap().success();
        assert!(ok, "git {args:?}");
    }

    fn repo() -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        let p = d.path();
        git(p, &["init", "-q"]);
        fs::write(p.join(".gitignore"), "target/\n*.log\n").unwrap();
        fs::create_dir_all(p.join("core/target/debug")).unwrap();
        fs::write(p.join("core/target/debug/out"), "x").unwrap();
        fs::write(p.join("core/target/KEEP.md"), "k").unwrap();
        fs::write(p.join("a.py"), "a").unwrap();
        git(p, &["add", ".gitignore", "a.py"]);
        git(p, &["add", "-f", "core/target/KEEP.md"]);
        d
    }

    #[test]
    fn ignored_untracked_tracked_and_invalidation() {
        let d = repo();
        let root = d.path().to_str().unwrap();
        assert!(ignored(root, "core/target/debug/out"));
        assert!(ignored(root, "core/target/debug"), "a directory");
        assert!(ignored(root, "core/target/debug/"));
        assert!(!ignored(root, "core/target"), "a directory with a tracked file in it");
        assert!(!ignored(root, "core/target/KEEP.md"), "tracked: never ignored");
        assert!(!ignored(root, "a.py"));
        assert!(!ignored(root, "new.py"), "untracked, not ignored");
        assert!(!ignored(root, "../x.log") && !ignored(root, "") && !ignored(root, ".git/config"));
        assert_eq!(ignored_among(root, &["x.log", "a.py", "y.log"]), HashSet::from(["x.log".to_string(), "y.log".to_string()]));
        // The root .gitignore changes: the cached answer goes.
        fs::write(d.path().join(".gitignore"), "target/\n").unwrap();
        assert!(!ignored(root, "x.log"));
        // A .gitignore of a directory above the path.
        fs::create_dir_all(d.path().join("web")).unwrap();
        assert!(!ignored(root, "web/dist/app.js"));
        fs::write(d.path().join("web/.gitignore"), "dist/\n").unwrap();
        fs::create_dir_all(d.path().join("web/dist")).unwrap();
        assert!(ignored(root, "web/dist/app.js"));
        // info/exclude.
        assert!(!ignored(root, "scratch.txt"));
        fs::write(d.path().join(".git/info/exclude"), "scratch.txt\n").unwrap();
        assert!(ignored(root, "scratch.txt"));
        // Tracked after all (git add -f): the index changed.
        fs::write(d.path().join("scratch.txt"), "s").unwrap();
        git(d.path(), &["add", "-f", "scratch.txt"]);
        assert!(!ignored(root, "scratch.txt"));
    }

    #[test]
    fn no_repository_ignores_nothing() {
        let d = tempfile::tempdir().unwrap();
        assert!(!ignored(d.path().to_str().unwrap(), "target/x"));
        assert!(!ignored("/nonexistent/mascc-ignore", "target/x"));
    }
}
