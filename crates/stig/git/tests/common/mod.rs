//! Temporary repositories for the tests.
#![allow(dead_code)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

pub struct TestRepo {
    pub tmp: tempfile::TempDir,
    pub real: PathBuf,
    pub main: PathBuf,
    pub wt: Vec<(String, PathBuf)>,
}

impl TestRepo {
    pub fn wt(&self, name: &str) -> &Path {
        &self.wt.iter().find(|(n, _)| n == name).unwrap().1
    }
    pub fn common_dir(&self) -> PathBuf {
        self.main.join(".git")
    }
    /// The temporary directory holding the repository and its workspaces (a real path).
    pub fn base(&self) -> &Path {
        &self.real
    }
}

/// Run git; panics on failure. Returns stdout without its trailing newline.
pub fn git(cwd: &Path, args: &[&str]) -> String {
    let o = Command::new("git").args(args).current_dir(cwd).output().unwrap();
    assert!(o.status.success(), "git {}: {}", args.join(" "), String::from_utf8_lossy(&o.stderr));
    let s = String::from_utf8_lossy(&o.stdout).into_owned();
    s.strip_suffix('\n').map(str::to_string).unwrap_or(s)
}

pub fn git_fails(cwd: &Path, args: &[&str]) -> bool {
    !Command::new("git").args(args).current_dir(cwd).output().unwrap().status.success()
}

pub const DEFAULT_FILES: &[(&str, &str)] =
    &[("src/app.py", "def foo(a):\n    return a\n\n\ndef bar():\n    return foo(1)\n"), ("README.md", "# demo\n")];

pub fn write(root: &Path, rel: &str, content: &str) {
    let p = root.join(rel);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, content).unwrap();
}

pub fn commit_all(root: &Path, msg: &str) -> String {
    git(root, &["add", "-A"]);
    git(root, &["commit", "-q", "-m", msg]);
    git(root, &["rev-parse", "HEAD"])
}

/// A repository on `main` with `files` committed and a linked workspace `wt-<name>` on branch `<name>` per name.
pub fn make_repo(files: &[(&str, &str)], workspaces: &[&str]) -> TestRepo {
    let tmp = tempfile::Builder::new().prefix("mascc-git-test-").tempdir().unwrap();
    let real = fs::canonicalize(tmp.path()).unwrap();
    let main = real.join("main");
    fs::create_dir_all(&main).unwrap();
    git(&main, &["init", "-q", "-b", "main"]);
    git(&main, &["config", "user.name", "Test"]);
    git(&main, &["config", "user.email", "test@example.com"]);
    git(&main, &["config", "commit.gpgsign", "false"]);
    for (rel, content) in files {
        write(&main, rel, content);
    }
    commit_all(&main, "init");
    let mut wt = Vec::new();
    for name in workspaces {
        let dir = real.join(format!("wt-{name}"));
        git(&main, &["worktree", "add", "-q", "-b", name, dir.to_str().unwrap()]);
        wt.push((name.to_string(), fs::canonicalize(dir).unwrap()));
    }
    TestRepo { tmp, real, main, wt }
}

pub fn default_repo() -> TestRepo {
    make_repo(DEFAULT_FILES, &["a", "b"])
}
