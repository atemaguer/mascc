//! The commit `mascc --version` names: `MASCC_BUILD_REV` when the build sets it (scripts/release-linux.sh), else the
//! checkout's HEAD as git says (rebuilt when HEAD moves), else `unknown` (a build outside a git checkout).

use std::process::Command;

fn git(args: &[&str]) -> Option<String> {
    let o = Command::new("git").args(args).output().ok()?;
    o.status.success().then(|| String::from_utf8_lossy(&o.stdout).trim().to_string()).filter(|s| !s.is_empty())
}

fn main() {
    println!("cargo:rerun-if-env-changed=MASCC_BUILD_REV");
    let rev = match std::env::var("MASCC_BUILD_REV").ok().filter(|s| !s.trim().is_empty()) {
        Some(r) => r.trim().to_string(),
        None => {
            // Rebuild when HEAD, or the branch it is on, moves.
            for path in ["HEAD", "packed-refs"] {
                if let Some(p) = git(&["rev-parse", "--path-format=absolute", "--git-path", path]) {
                    println!("cargo:rerun-if-changed={p}");
                }
            }
            if let Some(r) = git(&["symbolic-ref", "-q", "HEAD"]).and_then(|r| git(&["rev-parse", "--path-format=absolute", "--git-path", &r])) {
                println!("cargo:rerun-if-changed={r}");
            }
            match git(&["rev-parse", "HEAD"]) {
                Some(r) if git(&["status", "--porcelain", "--untracked-files=no"]).is_some() => format!("{r}-dirty"),
                Some(r) => r,
                None => "unknown".to_string(),
            }
        }
    };
    println!("cargo:rustc-env=MASCC_BUILD_REV={rev}");
}
