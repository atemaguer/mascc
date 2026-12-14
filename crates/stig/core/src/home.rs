//! Where mascc keeps a repository's state: `$MASCC_HOME/repos/<project>-<12 hex>/`, one directory per
//! repository, keyed by the realpath of its git common dir. Its existence means mascc is enabled for the repository.

use sha1::{Digest, Sha1};
use std::fs;
use std::path::{Path, PathBuf};

pub fn sha1_hex(text: &[u8]) -> String {
    let mut h = Sha1::new();
    h.update(text);
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

/// Git blob oid of `content` (as `git hash-object`).
pub fn blob_oid(content: &[u8]) -> String {
    let mut h = Sha1::new();
    h.update(format!("blob {}\0", content.len()).as_bytes());
    h.update(content);
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

fn home_dir() -> PathBuf {
    std::env::var_os("HOME").filter(|h| !h.is_empty()).map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/"))
}

/// mascc's home: $MASCC_HOME, else ~/.mascc.
pub fn mascc_home() -> PathBuf {
    match std::env::var_os("MASCC_HOME").filter(|h| !h.is_empty()) {
        Some(h) => PathBuf::from(h),
        None => home_dir().join(".mascc"),
    }
}

/// Why a repository is not set up, as a host needs to read it: where mascc looked for its state and how that place
/// was derived ($MASCC_HOME, $HOME, or `/` because HOME is not set), and what is missing there (the state directory
/// itself, or this repository's under its `repos`). Reads only; where state is looked up is [`mascc_home`]'s.
/// Messages (spec/hooks.md §7 "Not set up"):
/// - `no mascc state directory (HOME is not set; looked in /.mascc)` (HOME empty: `HOME is empty`)
/// - `no mascc state directory (MASCC_HOME=/x does not exist)`
/// - `no mascc state directory (/h/.mascc does not exist)`
/// - `no mascc store (MASCC_STORE=/x does not exist; the first attach, hook or sync makes it, or `mascc setup`)` when
///   `$MASCC_STORE` is set
/// - `no state for this repository under <home>/repos (looked for <key>; run mascc setup)`, with `HOME is not
///   set; ` or `MASCC_HOME=/x; ` before `looked for` when the home was derived that way.
pub fn not_set_up_cause(common_dir: &Path) -> String {
    if let Some(s) = shared_store() {
        return format!("no mascc store (MASCC_STORE={} does not exist; the first attach, hook or sync makes it, or `mascc setup`)", s.display());
    }
    let home = mascc_home();
    let how = match (std::env::var_os("MASCC_HOME").filter(|h| !h.is_empty()), std::env::var_os("HOME")) {
        (Some(h), _) => Some(format!("MASCC_HOME={}", Path::new(&h).display())),
        (None, None) => Some("HOME is not set".to_string()),
        (None, Some(h)) if h.is_empty() => Some("HOME is empty".to_string()),
        (None, Some(_)) => None,
    };
    if !home.is_dir() {
        return match how {
            Some(h) if h.starts_with("MASCC_HOME=") => format!("no mascc state directory ({h} does not exist)"),
            Some(h) => format!("no mascc state directory ({h}; looked in {})", home.display()),
            None => format!("no mascc state directory ({} does not exist)", home.display()),
        };
    }
    let how = how.map(|h| format!("{h}; ")).unwrap_or_default();
    format!("no state for this repository under {} ({how}looked for {}; run `mascc setup`)", home.join("repos").display(), repo_key(common_dir))
}

/// `path.resolve`: absolute, normalized (no `.`/`..`), without touching the filesystem.
pub fn resolve(p: &Path) -> PathBuf {
    let abs = if p.is_absolute() { p.to_path_buf() } else { std::env::current_dir().unwrap_or_default().join(p) };
    let mut out = PathBuf::from("/");
    for c in abs.components() {
        match c {
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::Normal(s) => out.push(s),
            _ => {}
        }
    }
    out
}

fn sanitize(project: &str) -> String {
    let mut out = String::new();
    let mut in_bad = false;
    for c in project.chars() {
        if c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-' {
            out.push(c);
            in_bad = false;
        } else if !in_bad {
            out.push('-');
            in_bad = true;
        }
    }
    out
}

/// `<project>-<12 hex of the common dir's realpath>`.
pub fn repo_key(common_dir: &Path) -> String {
    let real = fs::canonicalize(common_dir).unwrap_or_else(|_| resolve(common_dir));
    let base = real.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let project = if base == ".git" {
        real.parent().and_then(|p| p.file_name()).map(|s| s.to_string_lossy().into_owned()).unwrap_or_default()
    } else {
        base.strip_suffix(".git").unwrap_or(&base).to_string()
    };
    let name = sanitize(&project);
    let name = if name.is_empty() { "repo".to_string() } else { name };
    let hex = sha1_hex(real.to_string_lossy().as_bytes());
    format!("{name}-{}", &hex[..12])
}

/// `$MASCC_STORE`: the store every repository this process resolves uses (spec/distributed.md "A store shared by
/// several repositories"), as an absolute path; None when unset or empty.
pub fn shared_store() -> Option<PathBuf> {
    std::env::var_os("MASCC_STORE").filter(|s| !s.is_empty()).map(|s| resolve(Path::new(&s)))
}

/// Where the state of the repository with this common dir lives (or would): `$MASCC_STORE` when set; else
/// `$MASCC_HOME/repos/<key>`, or, when that is a link (`mascc setup --store <dir>`), the store it links to.
pub fn state_dir_for(common_dir: &Path) -> PathBuf {
    if let Some(s) = shared_store() {
        return s;
    }
    let dir = mascc_home().join("repos").join(repo_key(common_dir));
    linked_store(&dir).unwrap_or(dir)
}

/// The store a state directory's link names (absolute), when `dir` is a link.
fn linked_store(dir: &Path) -> Option<PathBuf> {
    let t = fs::read_link(dir).ok()?;
    Some(resolve(&dir.parent().unwrap_or(Path::new("/")).join(t)))
}

/// The state directory of a workspace's `repository` (its repository's key, [`repo_key`], or its store's name):
/// `$MASCC_STORE` when set (every repository of the process uses it); else `$MASCC_HOME/repos/<repository>` (a link,
/// for a repository joined to a shared store); else the store a link under `repos` names, when one is called that.
pub fn repository_dir(repository: &str) -> PathBuf {
    if let Some(s) = shared_store() {
        return s;
    }
    let repos = mascc_home().join("repos");
    let dir = repos.join(repository);
    if dir.exists() {
        return dir;
    }
    if let Ok(rd) = fs::read_dir(&repos) {
        for e in rd.flatten() {
            if let Some(t) = linked_store(&e.path()).filter(|t| t.file_name().is_some_and(|n| n.to_string_lossy() == repository)) {
                return t;
            }
        }
    }
    dir
}

/// Record which repository a state directory belongs to.
pub fn write_repo_info(dir: &Path, common_dir: &Path, iso_now: &str) {
    let file = dir.join("repo.json");
    if file.exists() {
        return;
    }
    let v = serde_json::json!({ "commonDir": resolve(common_dir).to_string_lossy(), "createdAt": iso_now });
    let _ = fs::write(file, format!("{}\n", crate::json::pretty(&v)));
}

/// Append one line to `<data_dir>/errors.log` (or `$HOME/.mascc/errors.log` without a repository): ISO time and the
/// message (src/context.ts logError). Never fails: the hook must never fail the agent.
pub fn log_error(data_dir: Option<&Path>, msg: &str) {
    use std::io::Write;
    let dir = data_dir.map(Path::to_path_buf).unwrap_or_else(|| PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| "/tmp".into())).join(".mascc"));
    let _ = fs::create_dir_all(&dir);
    if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(dir.join("errors.log")) {
        let _ = writeln!(f, "{} {msg}", crate::clock::iso(crate::clock::wall_ms()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hashes() {
        assert_eq!(sha1_hex(b"abc"), "a9993e364706816aba3e25717850c26c9cd0d89d");
        assert_eq!(blob_oid(b""), "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391");
    }

    #[test]
    fn keys() {
        assert_eq!(sanitize("my proj!x"), "my-proj-x");
        let k = repo_key(Path::new("/nonexistent/some repo/.git"));
        assert!(k.starts_with("some-repo-"), "{k}");
        assert_eq!(k.len(), "some-repo-".len() + 12);
    }
}
