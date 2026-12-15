//! The git mascc runs, and whether it is new enough (spec/cli.md "Requirements").
//!
//! mascc needs git [`MIN`] or newer. What needs a version:
//! - `git merge-tree --write-tree` (with `--name-only`, `--no-messages`): git 2.38. The sync, the check and prepare's
//!   candidate merge, the branch summaries' merge preview, and a clone coordinator's merge with the shared remote. No
//!   cheap fallback: older git has no merge that writes a tree without a working tree.
//! - `git merge-tree --merge-base=<tree>`: git 2.40. The sync of a workspace with uncommitted changes. With 2.38 and
//!   2.39, the same merge is made from commits on no ref whose merge base is that tree ([`merge_base_option`]).
//! - Older features (`rev-parse --path-format`: 2.31; `git switch`: 2.23; trailer options of `--format`: 2.22) are
//!   covered by the minimum.
//!
//! The version is read once per process (`git --version`), and kept in `$MASCC_HOME/git-version` keyed by the git
//! binary's path, size and modification time, so that a hook process, which must not start processes on its hot path,
//! starts none for it after the first.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// The oldest git mascc runs with.
pub const MIN: (u32, u32) = (2, 38);
/// `git merge-tree --merge-base` (git 2.40); older git gets [`merge_base_option`]'s fallback.
pub const MERGE_BASE_OPTION: (u32, u32) = (2, 40);

/// A git version, as `git --version` prints it (`git version 2.34.1`, `git version 2.39.5 (Apple Git-154)`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitVersion {
    pub major: u32,
    pub minor: u32,
    pub patch: u32,
    /// The number as git printed it (`2.39.5`).
    pub text: String,
}

impl GitVersion {
    pub fn at_least(&self, (major, minor): (u32, u32)) -> bool {
        (self.major, self.minor) >= (major, minor)
    }
}

/// `git version 2.34.1` → 2.34.1 (also `2.39.2.windows.1`, `2.45.0-rc1`).
pub fn parse(out: &str) -> Option<GitVersion> {
    let word = out.split_whitespace().find(|w| w.chars().next().is_some_and(|c| c.is_ascii_digit()))?;
    let mut nums = word.split(|c: char| !c.is_ascii_digit()).map(|n| n.parse::<u32>().ok());
    let major = nums.next()??;
    let minor = nums.next().flatten().unwrap_or(0);
    let patch = nums.next().flatten().unwrap_or(0);
    let text = word.split('.').take(3).collect::<Vec<_>>().join(".");
    Some(GitVersion { major, minor, patch, text })
}

/// Why mascc can't run with the git it found: one sentence, naming the version needed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TooOld(pub String);

impl std::fmt::Display for TooOld {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// The first `git` on PATH, as `Command::new("git")` finds it (`mascc version` reports whether there is one).
pub fn git_on_path() -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path).map(|d| d.join("git")).find(|p| {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    })
}

/// The git program mascc runs: `git`, as PATH finds it; except macOS's `/usr/bin/git`, a shim that runs `xcrun` to find
/// the developer tools' git at every start (about 20 ms per git process, more on a busy machine: a hook runs several):
/// then that git, found as `xcrun` finds it (`DEVELOPER_DIR`, else the directory `xcode-select` chose, else Xcode's or
/// the Command Line Tools'). Resolved once per process.
pub fn program() -> &'static std::ffi::OsStr {
    static P: std::sync::OnceLock<std::ffi::OsString> = std::sync::OnceLock::new();
    P.get_or_init(|| match git_on_path() {
        Some(p) if p == Path::new("/usr/bin/git") && cfg!(target_os = "macos") => developer_git().map(Into::into).unwrap_or_else(|| "git".into()),
        _ => "git".into(),
    })
}

/// The developer tools' git behind macOS's `/usr/bin/git` (None: not found; the shim is used).
fn developer_git() -> Option<PathBuf> {
    let env = std::env::var_os("DEVELOPER_DIR").filter(|d| !d.is_empty()).map(PathBuf::from);
    let chosen = env.or_else(|| std::fs::read_link("/var/db/xcode_select_link").ok());
    let dirs: Vec<PathBuf> = match chosen {
        // DEVELOPER_DIR may name the app itself (`/Applications/Xcode.app`).
        Some(d) => vec![d.join("Contents/Developer"), d],
        None => vec![PathBuf::from("/Applications/Xcode.app/Contents/Developer"), PathBuf::from("/Library/Developer/CommandLineTools")],
    };
    dirs.into_iter().map(|d| d.join("usr/bin/git")).find(|g| {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(g).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    })
}

fn stat_key(p: &Path) -> Option<String> {
    let m = std::fs::metadata(p).ok()?;
    let mtime = m.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?.as_nanos();
    Some(format!("{}\t{}\t{mtime}", p.display(), m.len()))
}

fn cache_file() -> PathBuf {
    mascc_stig_core::home::mascc_home().join("git-version")
}

fn read_version() -> Result<GitVersion, TooOld> {
    let Some(bin) = git_on_path() else {
        return Err(TooOld(format!("mascc needs git {}.{} or newer, and found no git on PATH", MIN.0, MIN.1)));
    };
    let key = stat_key(&bin);
    if let (Some(key), Ok(cached)) = (&key, std::fs::read_to_string(cache_file())) {
        if let Some((k, v)) = cached.trim_end().rsplit_once('\t') {
            if k == key {
                if let Some(v) = parse(v) {
                    return Ok(v);
                }
            }
        }
    }
    let out = std::process::Command::new(&bin).arg("--version").output().map_err(|e| TooOld(format!("mascc could not run git ({}): {e}", bin.display())))?;
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    let Some(v) = parse(&text) else {
        return Err(TooOld(format!("mascc could not read git's version ({}: {:?})", bin.display(), text.trim())));
    };
    // Kept only in a state directory that exists: a command must not make mascc's home as a side effect (it would
    // hide "no mascc state directory" from the next one, spec/hooks.md §7 "Not set up").
    let f = cache_file();
    if let (Some(key), true) = (key, f.parent().is_some_and(Path::is_dir)) {
        let tmp = f.with_extension(format!("tmp{}", std::process::id()));
        if std::fs::write(&tmp, format!("{key}\t{}\n", v.text)).is_ok() {
            let _ = std::fs::rename(&tmp, &f);
        }
    }
    Ok(v)
}

/// The git on PATH and its version (read once per process).
pub fn version() -> Result<GitVersion, TooOld> {
    static V: OnceLock<Result<GitVersion, TooOld>> = OnceLock::new();
    V.get_or_init(read_version).clone()
}

/// Ok when the git on PATH is new enough for mascc; else the sentence to show (commands and `serve` refuse with it;
/// the hook logs it once and tells the agent once).
pub fn require() -> Result<GitVersion, TooOld> {
    let v = version()?;
    if v.at_least(MIN) {
        return Ok(v);
    }
    let bin = git_on_path().map(|p| format!(" ({})", p.display())).unwrap_or_default();
    Err(TooOld(format!(
        "mascc needs git {}.{} or newer (for `git merge-tree --write-tree`), and the git on PATH{bin} is {}; install a newer git, or put one first on mascc's PATH",
        MIN.0, MIN.1, v.text
    )))
}

/// Whether this git has `git merge-tree --merge-base` (2.40). An unknown version is taken as a current one.
pub fn merge_base_option() -> bool {
    version().map(|v| v.at_least(MERGE_BASE_OPTION)).unwrap_or(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses() {
        let v = parse("git version 2.34.1\n").unwrap();
        assert_eq!((v.major, v.minor, v.patch, v.text.as_str()), (2, 34, 1, "2.34.1"));
        let v = parse("git version 2.39.5 (Apple Git-154)").unwrap();
        assert_eq!((v.minor, v.patch), (39, 5));
        assert_eq!(parse("git version 2.39.2.windows.1").unwrap().text, "2.39.2");
        assert_eq!(parse("git version 2.45.0-rc1").unwrap().minor, 45);
        assert!(parse("nope").is_none());
        assert!(!parse("git version 2.37.9").unwrap().at_least(MIN));
        assert!(parse("git version 2.38.0").unwrap().at_least(MIN));
        assert!(parse("git version 3.0").unwrap().at_least(MERGE_BASE_OPTION));
    }
}
