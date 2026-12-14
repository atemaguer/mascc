//! What `mascc version` reports of the build (spec/cli.md "mascc version"):
//! - the commit (`MASCC_BUILD_REV`): `MASCC_BUILD_REV` when the build sets it (scripts/release.sh), else the checkout's
//!   HEAD as git says (rebuilt when HEAD moves), with `-dirty` for uncommitted changes, else `unknown` (a build outside
//!   a git checkout);
//! - when it was built (`MASCC_BUILD_EPOCH`, seconds): `SOURCE_DATE_EPOCH` when set, else the commit's time, so that two
//!   builds of one commit say the same; empty when neither is known;
//! - the target triple (`MASCC_BUILD_TARGET`), as cargo gives it.

use std::process::Command;

fn git(args: &[&str]) -> Option<String> {
    let o = Command::new("git").args(args).output().ok()?;
    o.status.success().then(|| String::from_utf8_lossy(&o.stdout).trim().to_string()).filter(|s| !s.is_empty())
}

fn main() {
    println!("cargo:rerun-if-env-changed=MASCC_BUILD_REV");
    println!("cargo:rerun-if-env-changed=SOURCE_DATE_EPOCH");
    println!("cargo:rustc-env=MASCC_BUILD_TARGET={}", std::env::var("TARGET").unwrap_or_default());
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
    let epoch = std::env::var("SOURCE_DATE_EPOCH").ok().filter(|s| s.trim().parse::<i64>().is_ok()).or_else(|| {
        // The commit's time: of MASCC_BUILD_REV when this checkout has it, else of HEAD.
        let id = rev.trim_end_matches("-dirty");
        git(&["show", "-s", "--format=%ct", id, "--"]).or_else(|| git(&["show", "-s", "--format=%ct", "HEAD", "--"]))
    });
    println!("cargo:rustc-env=MASCC_BUILD_EPOCH={}", epoch.map(|e| e.trim().to_string()).unwrap_or_default());
}
