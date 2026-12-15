//! Object contents through one long-running `git cat-file --batch` per repository directory, instead of a `git show`
//! process per file: the landing check reads hundreds of file versions, and starting git costs more than reading.
//! `show(cwd, "<rev>:<path>")` answers as `git_maybe(cwd, ["show", "<rev>:<path>"])` does for a file (one trailing
//! newline trimmed, invalid UTF-8 replaced); anything that isn't a blob (a directory) is asked of `git show` itself.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::{Mutex, OnceLock};

use crate::git::git_maybe;

struct Batch {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

impl Drop for Batch {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn procs() -> &'static Mutex<HashMap<PathBuf, Batch>> {
    static P: OnceLock<Mutex<HashMap<PathBuf, Batch>>> = OnceLock::new();
    P.get_or_init(|| Mutex::new(HashMap::new()))
}

fn start(cwd: &Path) -> Option<Batch> {
    let mut child = Command::new(crate::version::program());
    child
        .args(["cat-file", "--batch"])
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    crate::git::in_overlay(&mut child, cwd);
    crate::git::in_view(&mut child);
    // It lives as long as this process: it must not hold another thread's pipe open.
    let mut child = crate::child::stdio_only(&mut child).spawn().ok()?;
    let stdin = child.stdin.take()?;
    let stdout = BufReader::new(child.stdout.take()?);
    Some(Batch { child, stdin, stdout })
}

enum Answer {
    Blob(Vec<u8>),
    Missing,
    /// Not a blob (a tree, a commit): its type and contents.
    Other(String, Vec<u8>),
}

fn ask(b: &mut Batch, spec: &str) -> std::io::Result<Answer> {
    b.stdin.write_all(spec.as_bytes())?;
    b.stdin.write_all(b"\n")?;
    b.stdin.flush()?;
    let mut header = String::new();
    if b.stdout.read_line(&mut header)? == 0 {
        return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "cat-file ended"));
    }
    let h = header.trim_end_matches('\n');
    let parts: Vec<&str> = h.split(' ').collect();
    // "<oid> <type> <size>", else "<spec> missing" / "<spec> ambiguous" (the spec may contain spaces).
    if parts.len() >= 3 {
        if let Ok(size) = parts[parts.len() - 1].parse::<usize>() {
            let ty = parts[parts.len() - 2];
            let mut buf = vec![0u8; size + 1];
            b.stdout.read_exact(&mut buf)?;
            buf.pop(); // the newline after the contents
            return Ok(if ty == "blob" { Answer::Blob(buf) } else { Answer::Other(ty.to_string(), buf) });
        }
    }
    Ok(Answer::Missing)
}

/// The contents of `spec` (`<rev>:<path>`, or a blob id), as `git show <spec>` prints a file; None when it doesn't
/// exist. A spec with a newline goes to `git show`.
pub fn show(cwd: impl AsRef<Path>, spec: &str) -> Option<String> {
    let cwd = cwd.as_ref();
    if spec.contains('\n') || spec.is_empty() {
        return git_maybe(cwd, &["show", spec]);
    }
    match answer_of(cwd, spec) {
        Some(Answer::Blob(bytes)) => {
            let mut s = String::from_utf8_lossy(&bytes).into_owned();
            if s.ends_with('\n') {
                s.pop();
            }
            Some(s)
        }
        Some(Answer::Missing) => None,
        Some(Answer::Other(..)) | None => git_maybe(cwd, &["show", spec]),
    }
}

/// The object `spec` names (`<rev>:<path>`, an object id), raw, with its type (`blob`, `commit`, …): None when it
/// doesn't exist or can't be read.
pub fn object(cwd: impl AsRef<Path>, spec: &str) -> Option<(String, Vec<u8>)> {
    if spec.contains('\n') || spec.is_empty() {
        return None;
    }
    match answer_of(cwd.as_ref(), spec)? {
        Answer::Blob(b) => Some(("blob".into(), b)),
        Answer::Other(ty, b) => Some((ty, b)),
        Answer::Missing => None,
    }
}

fn answer_of(cwd: &Path, spec: &str) -> Option<Answer> {
    let answer = {
        let mut m = procs().lock().unwrap_or_else(|e| e.into_inner());
        let tag = crate::git::view_tag();
        let key = if tag.is_empty() { cwd.to_path_buf() } else { PathBuf::from(format!("{}{tag}", cwd.display())) };
        if !m.contains_key(&key) {
            m.insert(key.clone(), start(cwd)?);
        }
        let r = ask(m.get_mut(&key).unwrap(), spec);
        if r.is_err() {
            m.remove(&key); // a broken process: start a new one next time
        }
        r
    };
    answer.ok()
}

/// `git cat-file blob <oid>`'s answer, through the batch process.
pub fn blob(cwd: impl AsRef<Path>, oid: &str) -> Option<String> {
    show(cwd, oid)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn answers_as_git_show() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        let git = |args: &[&str]| {
            let o = Command::new("git").args(args).current_dir(d).env("GIT_AUTHOR_NAME", "t").env("GIT_AUTHOR_EMAIL", "t@t").env("GIT_COMMITTER_NAME", "t").env("GIT_COMMITTER_EMAIL", "t@t").output().unwrap();
            assert!(o.status.success(), "{args:?}");
            String::from_utf8(o.stdout).unwrap().trim().to_string()
        };
        git(&["init", "-q"]);
        std::fs::create_dir(d.join("sub")).unwrap();
        std::fs::write(d.join("a.txt"), "one\ntwo\n").unwrap();
        std::fs::write(d.join("b.txt"), "no newline").unwrap();
        std::fs::write(d.join("my file.txt"), "\n\n").unwrap();
        std::fs::write(d.join("sub/c.txt"), "c\n").unwrap();
        git(&["add", "-A"]);
        git(&["commit", "-q", "-m", "x"]);
        let head = git(&["rev-parse", "HEAD"]);
        for spec in [format!("{head}:a.txt"), format!("{head}:b.txt"), format!("{head}:my file.txt"), format!("{head}:sub"), format!("{head}:nope"), "HEAD:a.txt".into()] {
            assert_eq!(show(d, &spec), git_maybe(d, &["show", &spec]), "{spec}");
        }
        // Objects written after the batch process started are found.
        std::fs::write(d.join("a.txt"), "three\n").unwrap();
        git(&["commit", "-q", "-am", "y"]);
        let head2 = git(&["rev-parse", "HEAD"]);
        assert_eq!(show(d, &format!("{head2}:a.txt")).as_deref(), Some("three"));
        let oid = git(&["rev-parse", &format!("{head}:a.txt")]);
        assert_eq!(blob(d, &oid), git_maybe(d, &["cat-file", "blob", &oid]));
    }
}
