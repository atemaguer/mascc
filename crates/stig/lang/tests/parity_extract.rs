//! Parity with the recorded outputs of tool calls → accesses: each scenario of the frozen fixtures (tests/common) is
//! replayed in a fresh directory with the same files; paths are compared with the directory as `<ROOT>`.

mod common;

use std::path::Path;

use common::{fixture, Check};
use mascc_stig_lang::extract::{capture_accesses, capture_pre, watch_files, write_targets, ExtractCtx};
use serde_json::Value;

struct TempDir(std::path::PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn temp_dir(k: usize) -> TempDir {
    let base = std::env::temp_dir().join(format!("mascc-lang-extract-{}-{k}-{}", std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
    std::fs::create_dir_all(&base).unwrap();
    TempDir(std::fs::canonicalize(&base).unwrap())
}

fn sub(v: &Value, root: &str) -> Value {
    serde_json::from_str(&v.to_string().replace("<ROOT>", root)).unwrap()
}

fn unsub(v: &Value, root: &str) -> Value {
    serde_json::from_str(&v.to_string().replace(root, "<ROOT>")).unwrap()
}

fn write(root: &Path, rel: &str, text: &str) {
    let p = root.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, text).unwrap();
}

#[test]
fn extract_parity() {
    let want = fixture("extract");
    let base = want["base"].as_object().unwrap();
    let mut check = Check::new("extract");
    for (k, s) in want["scenarios"].as_array().unwrap().iter().enumerate() {
        let dir = temp_dir(k);
        let root = dir.0.to_string_lossy().into_owned();
        for (p, t) in base {
            write(&dir.0, p, t.as_str().unwrap());
        }
        let call = &s["call"];
        let tool = call["tool"].as_str().unwrap();
        let input = sub(&call["input"], &root);
        let response = sub(&call["response"], &root);
        let ctx = ExtractCtx { cwd: root.clone(), workspaces: vec![root.clone()], ..Default::default() };
        let mut pre = capture_pre(tool, &input, &ctx);
        if let Some(w) = call.get("watch").and_then(Value::as_array) {
            let paths: Vec<String> = w.iter().map(|p| dir.0.join(p.as_str().unwrap()).to_string_lossy().into_owned()).collect();
            pre = watch_files(tool, &input, pre, || paths, &ctx);
        }
        let targets = write_targets(tool, &input, &root);
        if let Some(effect) = call.get("effect").and_then(Value::as_object) {
            for (p, t) in effect {
                match t.as_str() {
                    None => {
                        let _ = std::fs::remove_file(dir.0.join(p));
                    }
                    Some(t) => write(&dir.0, p, t),
                }
            }
        }
        let accesses = capture_accesses(tool, &input, &response, pre.as_ref(), &ctx);
        let label = || format!("scenario {k} ({tool} {})", call["input"]);
        check.eq(|| format!("{}: pre", label()), &unsub(&serde_json::to_value(&pre).unwrap(), &root), &s["pre"]);
        check.eq(|| format!("{}: targets", label()), &unsub(&serde_json::to_value(&targets).unwrap(), &root), &s["targets"]);
        // The frozen fixture names the touched copy by its root (`worktreeRoot`); accesses now name its workspace by id.
        let id = mascc_stig_git::kinds::local_id(&root);
        let got = serde_json::to_value(&accesses).unwrap().to_string().replace(&id, "<ID>");
        let want = s["accesses"].to_string().replace(r#""worktreeRoot":"<ROOT>""#, r#""workspaceId":"<ID>""#).replace(r#""worktreeRoot""#, r#""workspaceId""#);
        check.eq(|| format!("{}: accesses", label()), &unsub(&serde_json::from_str(&got).unwrap(), &root), &serde_json::from_str::<Value>(&want).unwrap());
    }
    check.finish();
}
