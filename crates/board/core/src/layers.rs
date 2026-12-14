//! The line between the messaging core and the work layer (spec/board.md §1.5), checked on the crate's sources.
//!
//! - **The core never names the work layer.** No core file (every `.rs` under `src/` but `lib.rs`, this file and
//!   `src/work/`) mentions the `work` module, a type or constant the work layer declares, or a work word (`task`,
//!   `claim`, ...) as an identifier, outside comments and strings. The wire's slots for work fields on core types
//!   are the exception: each such line is marked `part-slot`, and their number per file is fixed here, so a new
//!   crossing fails until it is argued for.
//! - **The work layer uses the core's public API and the part API only.** A `crate::<module>` path in `src/work/`
//!   names `part`, the work layer itself, a public module (`model`, `channel`, `events`, `inbox`, `meter`) with an item
//!   it declares `pub`, or a name the crate root exports; never the raw transaction (`.txn`) or the board's insides
//!   (`.inner`).
//!
//! `lib.rs` names both: it lists the parts and keeps the public paths.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

fn src() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("src")
}

fn rs_files(dir: &Path) -> Vec<PathBuf> {
    let mut out = vec![];
    let mut dirs = vec![dir.to_path_buf()];
    while let Some(d) = dirs.pop() {
        for e in std::fs::read_dir(&d).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                dirs.push(p);
            } else if p.extension().is_some_and(|x| x == "rs") {
                out.push(p);
            }
        }
    }
    out.sort();
    out
}

/// A line split into its code (string and char literals blanked) and its comment.
fn split(line: &str) -> (String, &str) {
    let b = line.as_bytes();
    let mut code = String::new();
    let mut i = 0;
    let mut in_str = false;
    while i < b.len() {
        let c = b[i] as char;
        if in_str {
            if c == '\\' {
                i += 2;
                continue;
            }
            if c == '"' {
                in_str = false;
                code.push('"');
            } else {
                code.push(' ');
            }
            i += 1;
            continue;
        }
        if c == '"' {
            in_str = true;
            code.push('"');
        } else if c == '/' && b.get(i + 1) == Some(&b'/') {
            return (code, &line[i..]);
        } else if c == '\'' && b.get(i + 2) == Some(&b'\'') {
            // A char literal ('x'); lifetimes ('a) are left as they are.
            code.push_str("' '");
            i += 3;
            continue;
        } else {
            code.push(c);
        }
        i += 1;
    }
    (code, "")
}

fn idents(code: &str) -> Vec<&str> {
    code.split(|c: char| !(c.is_alphanumeric() || c == '_')).filter(|s| !s.is_empty() && !s.starts_with(|c: char| c.is_ascii_digit())).collect()
}

/// Names declared in a file: `struct`, `enum`, `trait`, `type`, `const`, `static`, `mod` (and `pub fn` with `only_pub`).
fn declared(text: &str, only_pub: bool) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for line in text.lines() {
        let (code, _) = split(line);
        let t = code.trim();
        let rest = if only_pub {
            match t.strip_prefix("pub ") {
                Some(r) => r,
                None => continue,
            }
        } else {
            t.strip_prefix("pub(crate) ").or_else(|| t.strip_prefix("pub ")).unwrap_or(t)
        };
        let words = idents(rest);
        match words.as_slice() {
            ["use", ..] if only_pub => {
                // `pub use a::{b, c}` / `pub use a::b as c`: the last name of each path.
                for part in rest.trim_start_matches("use").split([',', '{', '}', ';']) {
                    if let Some(n) = idents(part).last() {
                        out.insert(n.to_string());
                    }
                }
            }
            [kw, name, ..] if ["struct", "enum", "trait", "type", "const", "static", "mod"].contains(kw) => {
                out.insert(name.to_string());
            }
            ["fn", name, ..] if only_pub => {
                out.insert(name.to_string());
            }
            _ => {}
        }
    }
    out
}

/// The words of the work layer the core never uses as identifiers.
const WORK_WORDS: &[&str] = &["work", "task", "tasks", "task_state", "task_states", "claim", "claims", "claim_token", "is_task", "readiness", "ready"];

/// The wire's slots for work fields in core files, and how many lines of each are marked `part-slot`.
const SLOTS: &[(&str, usize)] = &[
    // `Item.task`, `ThreadInfo.task_state`, and `Item::message` leaving the task empty.
    ("model.rs", 3),
    // `Filter.task_states`.
    ("events.rs", 1),
    // `Reply.claim_token`, and the reply giving it to the parts' veto; `ThreadsRequest.task_states`.
    ("items.rs", 3),
    // `ThreadInfo` made with its task state empty, for the parts to fill.
    ("inbox/threads.rs", 1),
    // `BoardConfig.tasks`, and its two constructors.
    ("board.rs", 3),
];

#[test]
fn the_core_never_names_the_work_layer() {
    let src = src();
    let work_dir = src.join("work");
    let mut work_names: BTreeSet<String> = BTreeSet::new();
    for f in rs_files(&work_dir) {
        work_names.extend(declared(&std::fs::read_to_string(&f).unwrap(), false));
    }
    // Names both layers declare for their own (a test module, a `kinds` module per layer, a table const per layer).
    for shared in ["tests", "model", "kinds", "types", "reasons", "MESSAGE"] {
        work_names.remove(shared);
    }
    assert!(work_names.contains("TaskState") && work_names.contains("WorkPart"), "the scan finds the work layer's names: {work_names:?}");
    let mut bad: Vec<String> = vec![];
    let mut slots: BTreeMap<String, usize> = BTreeMap::new();
    for f in rs_files(&src) {
        let rel = f.strip_prefix(&src).unwrap().to_string_lossy().replace('\\', "/");
        if f.starts_with(&work_dir) || rel == "lib.rs" || rel == "layers.rs" {
            continue;
        }
        for (n, line) in std::fs::read_to_string(&f).unwrap().lines().enumerate() {
            let (code, comment) = split(line);
            let hits: Vec<&str> = idents(&code).into_iter().filter(|w| WORK_WORDS.contains(w) || work_names.contains(*w)).collect();
            if hits.is_empty() {
                continue;
            }
            if comment.contains("part-slot") {
                *slots.entry(rel.clone()).or_default() += 1;
            } else {
                bad.push(format!("{rel}:{}: {hits:?}: {}", n + 1, line.trim()));
            }
        }
    }
    assert!(bad.is_empty(), "core files name the work layer (move the code behind the part API, crate::part):\n{}", bad.join("\n"));
    let want: BTreeMap<String, usize> = SLOTS.iter().map(|(f, n)| (f.to_string(), *n)).collect();
    assert_eq!(slots, want, "the part-slot lines of the core (the wire's work fields on core types) changed");
}

#[test]
fn the_work_layer_uses_the_public_api_and_the_part_api() {
    let src = src();
    let work_dir = src.join("work");
    // What a public module declares `pub`, by module.
    let mut public: BTreeMap<&str, BTreeSet<String>> = BTreeMap::new();
    for (m, files) in [("model", vec!["model.rs"]), ("channel", vec!["channel.rs"]), ("events", vec!["events.rs"]), ("meter", vec!["meter.rs"]), ("inbox", vec!["inbox/mod.rs", "inbox/deliver.rs", "inbox/digest.rs", "inbox/threads.rs"])] {
        let mut names = BTreeSet::new();
        for f in files {
            names.extend(declared(&std::fs::read_to_string(src.join(f)).unwrap(), true));
        }
        public.insert(m, names);
    }
    let root = declared(&std::fs::read_to_string(src.join("lib.rs")).unwrap(), true);
    let mut bad: Vec<String> = vec![];
    for f in rs_files(&work_dir) {
        let rel = f.strip_prefix(&src).unwrap().to_string_lossy().replace('\\', "/");
        let text = std::fs::read_to_string(&f).unwrap();
        // `use crate::x::{a, b}` over several lines: join each `use` with what follows up to its `;`.
        let mut joined = String::new();
        for line in text.lines() {
            let (code, _) = split(line);
            joined.push_str(&code);
            joined.push('\n');
        }
        for (n, line) in joined.lines().enumerate() {
            if line.contains(".txn") || line.contains(".inner") {
                bad.push(format!("{rel}:{}: the core's insides (the raw transaction, the board's state): {}", n + 1, line.trim()));
            }
        }
        let mut rest = joined.as_str();
        while let Some(at) = rest.find("crate::") {
            let after = &rest[at + "crate::".len()..];
            let first: String = after.chars().take_while(|c| c.is_alphanumeric() || *c == '_').collect();
            let tail = &after[first.len()..];
            // The names a path takes: `x` or `{x, y}` (or `x::...`).
            let names_in = |t: &'_ str| -> Vec<String> {
                match t.strip_prefix('{') {
                    Some(group) => group.split('}').next().unwrap_or("").split(',').filter_map(|p| idents(p).first().map(|s| s.to_string())).collect(),
                    None => idents(t).first().map(|s| s.to_string()).into_iter().collect(),
                }
            };
            let ok = match first.as_str() {
                "part" | "work" => true,
                m if public.contains_key(m) => names_in(tail.strip_prefix("::").unwrap_or("")).iter().all(|n| public[m].contains(n)),
                "" => names_in(after).iter().all(|n| root.contains(n)),
                name => root.contains(name),
            };
            if !ok {
                let line = joined[..joined.len() - rest.len() + at].lines().count();
                bad.push(format!("{rel}:{line}: crate::{first}{}", tail.lines().next().unwrap_or("")));
            }
            rest = after;
        }
    }
    assert!(bad.is_empty(), "the work layer reaches past the public API and the part API (crate::part):\n{}", bad.join("\n"));
}

#[test]
fn the_digest_sections_are_the_parts() {
    assert_eq!(crate::core_inbox::sections::all(), crate::inbox::sections::ALL.to_vec());
}
