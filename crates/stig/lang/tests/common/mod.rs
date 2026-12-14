//! Shared helpers of the parity tests: the fixtures in tests/fixtures hold the expected outputs. They are
//! frozen: nothing regenerates them. One deliberate change was patched in: a Python keyword argument's name
//! (`f(limit=3)`) is no use of a `limit` in scope, so files.json's references.all/lines and namerefs.json's
//! namesIn/byLine don't list it.
#![allow(dead_code)]

use std::io::Read;
use std::path::PathBuf;

use serde_json::Value;

pub fn fixture(name: &str) -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures").join(format!("{name}.json.gz"));
    let file = std::fs::File::open(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    let mut s = String::new();
    flate2::read::GzDecoder::new(file).read_to_string(&mut s).unwrap();
    serde_json::from_str(&s).unwrap()
}

pub struct File {
    pub project: String,
    pub path: String,
    pub content: String,
}

pub struct Corpus {
    pub files: Vec<File>,
    pub raw: Value,
}

pub fn corpus() -> Corpus {
    let raw = fixture("corpus");
    let files = raw["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| File { project: s(&f["project"]), path: s(&f["path"]), content: s(&f["content"]) })
        .collect();
    Corpus { files, raw }
}

pub fn s(v: &Value) -> String {
    v.as_str().unwrap_or_else(|| panic!("not a string: {v}")).to_string()
}

/// The pairs of versions the fixtures' diffs were computed on: git history, then the synthetic edits.
pub fn pairs(c: &Corpus) -> Vec<(String, String, String, String)> {
    let mut out = Vec::new();
    for h in c.raw["history"].as_array().unwrap() {
        out.push((s(&h["project"]), s(&h["path"]), s(&h["before"]), s(&h["after"])));
    }
    for m in c.raw["mutations"].as_array().unwrap() {
        let f = &c.files[m["file"].as_u64().unwrap() as usize];
        let mut lines: Vec<&str> = f.content.split('\n').collect();
        let text = s(&m["text"]);
        lines[m["line"].as_u64().unwrap() as usize - 1] = &text;
        out.push((f.project.clone(), f.path.clone(), f.content.clone(), lines.join("\n")));
    }
    out
}

/// UTF-16 offset of a byte offset (the TypeScript build's offsets are UTF-16).
pub fn u16_at(content: &str, byte: usize) -> usize {
    content[..byte].chars().map(char::len_utf16).sum()
}

/// Compare and collect mismatches (reported together, so one run shows them all).
pub struct Check {
    pub what: String,
    pub total: usize,
    pub failures: Vec<String>,
}

impl Check {
    pub fn new(what: &str) -> Self {
        Check { what: what.into(), total: 0, failures: Vec::new() }
    }

    pub fn eq(&mut self, label: impl FnOnce() -> String, got: &Value, want: &Value) {
        self.total += 1;
        if got != want {
            let g = got.to_string();
            let w = want.to_string();
            let at = g.bytes().zip(w.bytes()).position(|(a, b)| a != b).unwrap_or(g.len().min(w.len()));
            let from = at.saturating_sub(150);
            let cut = |x: &str| -> String { x.get(from..(at + 250).min(x.len())).unwrap_or(x).to_string() };
            self.failures.push(format!("{}\n   got: …{}\n  want: …{}", label(), cut(&g), cut(&w)));
        }
    }

    pub fn finish(self) {
        eprintln!("{}: {} of {} match", self.what, self.total - self.failures.len(), self.total);
        if !self.failures.is_empty() {
            for f in self.failures.iter().take(15) {
                eprintln!("MISMATCH {f}");
            }
            panic!("{}: {} mismatches of {}", self.what, self.failures.len(), self.total);
        }
    }
}
