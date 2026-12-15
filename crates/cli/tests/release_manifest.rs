//! A release's manifest.json (scripts/release.sh, scripts/release/manifest.py) has exactly the keys docs/install.md
//! promises: a host copies it as its lock file and checks downloads against it.

use std::process::Command;

#[test]
fn manifest_json_has_exactly_the_documented_keys() {
    let dir = tempfile::tempdir().unwrap();
    // The binary's own report, as scripts/release.sh takes it from one of the release's binaries.
    let o = Command::new(env!("CARGO_BIN_EXE_mascc")).args(["version", "--json"]).current_dir(dir.path()).env("GIT_CEILING_DIRECTORIES", dir.path()).output().unwrap();
    assert!(o.status.success());
    let info = dir.path().join("version.json");
    std::fs::write(&info, &o.stdout).unwrap();
    let tsv = dir.path().join("targets.tsv");
    std::fs::write(&tsv, "x86_64-unknown-linux-musl\tmascc-9.9.9-x86_64-unknown-linux-musl.tar.gz\tab12\t42\naarch64-apple-darwin\tmascc-9.9.9-aarch64-apple-darwin.tar.gz\tcd34\t7\n").unwrap();
    let out = dir.path().join("manifest.json");
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/../../scripts/release/manifest.py");
    let r = Command::new("python3").arg("-I").arg(script).arg(&info).arg(&tsv).args(["9.9.9", "c0ffee"]).arg(&out).output().expect("python3");
    assert!(r.status.success(), "{}", String::from_utf8_lossy(&r.stderr));
    let m: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&out).unwrap()).unwrap();

    let keys: Vec<&str> = m.as_object().unwrap().keys().map(String::as_str).collect();
    assert_eq!(keys, ["version", "commit", "store_schema", "log_format", "min_git", "features", "targets"]);
    let v: serde_json::Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!((m["version"].as_str(), m["commit"].as_str()), (Some("9.9.9"), Some("c0ffee")));
    for k in ["store_schema", "log_format", "min_git", "features"] {
        assert_eq!(m[k], v[k], "{k}: as `mascc version --json` says");
    }
    let targets = m["targets"].as_array().unwrap();
    assert_eq!(targets.len(), 2);
    for t in targets {
        let keys: Vec<&str> = t.as_object().unwrap().keys().map(String::as_str).collect();
        assert_eq!(keys, ["target", "file", "sha256", "size"]);
        assert!(t["size"].is_u64());
    }
    assert_eq!(targets[0]["target"], "aarch64-apple-darwin", "sorted by target");
    assert_eq!(targets[1]["file"], "mascc-9.9.9-x86_64-unknown-linux-musl.tar.gz");
}
