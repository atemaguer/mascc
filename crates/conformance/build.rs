//! The client stubs of mascc.v1 (proto/mascc/v1, `mascc serve`) and mascc.board.v1 (proto/mascc/board/v1,
//! `mascc board serve`), generated from the public definitions as any client would generate them, with the protoc of
//! the protoc-bin-vendored crate. The suite links no mascc crate.
//!
//! It also reads, from spec/board.md, the board's event types (the table of §8.2) and the metadata entries of its test
//! controls (§10.2), and writes them as constants (`$OUT_DIR/board_spec.rs`, included by `src/board.rs`): the suite
//! takes these names from the specification, as an outside client would, not from the board's code.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let root = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR")?).join("../../proto");
    // google/rpc/status.proto (vendored from googleapis): the error detail's envelope.
    let files: Vec<PathBuf> = [
        "mascc/v1/txn",
        "mascc/v1/error",
        "mascc/v1/watch",
        "mascc/v1/events",
        "mascc/v1/mascc",
        "mascc/board/v1/types",
        "mascc/board/v1/events",
        "mascc/board/v1/error",
        "mascc/board/v1/board",
        "google/rpc/status",
    ]
    .iter()
    .map(|f| root.join(format!("{f}.proto")))
    .collect();
    for f in &files {
        println!("cargo:rerun-if-changed={}", f.display());
    }
    let mut config = tonic_prost_build::Config::new();
    config.protoc_executable(protoc_bin_vendored::protoc_bin_path()?);
    tonic_prost_build::configure().build_server(false).compile_with_config(config, &files, &[root, protoc_bin_vendored::include_path()?])?;
    board_spec(&PathBuf::from(std::env::var("CARGO_MANIFEST_DIR")?).join("../../spec/board.md"), &PathBuf::from(std::env::var("OUT_DIR")?).join("board_spec.rs"))
}

/// A constant's name for a name of the specification: `channel.created` → `CHANNEL_CREATED`.
fn const_name(s: &str) -> String {
    s.chars().map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_uppercase() } else { '_' }).collect()
}

/// The event types of spec/board.md §8.2 (a row's first cell: `mascc.board.<noun>.<verb>.v<n>`, then `.<verb>.v<n>`
/// for more of that noun) and the test controls of §10.2 (`- \`mascc-board-test-<name>: ...\``), as constants: `ev::*`
/// and `TEST_*`. A specification without either fails the build.
fn board_spec(spec: &Path, out: &Path) -> Result<(), Box<dyn std::error::Error>> {
    println!("cargo:rerun-if-changed={}", spec.display());
    let text = std::fs::read_to_string(spec)?;
    let mut events = String::new();
    let mut controls = String::new();
    let mut section = "";
    for line in text.lines() {
        if let Some(h) = line.strip_prefix("### ") {
            section = h.split_whitespace().next().unwrap_or("");
            continue;
        }
        if section == "8.2" && line.starts_with("| `mascc.board.") {
            let cell = line.split('|').nth(1).unwrap_or("");
            let mut noun = "";
            for t in cell.split('`').skip(1).step_by(2) {
                let (name, verb) = match t.strip_prefix("mascc.board.") {
                    Some(rest) => {
                        let (n, v) = rest.split_once('.').ok_or_else(|| format!("§8.2: {t}: no verb"))?;
                        noun = n;
                        (t.to_string(), v)
                    }
                    None if !noun.is_empty() && t.starts_with('.') => (format!("mascc.board.{noun}{t}"), &t[1..]),
                    None => return Err(format!("§8.2: {t}: not an event type").into()),
                };
                let verb = verb.rsplit_once(".v").ok_or_else(|| format!("§8.2: {t}: no major version"))?.0;
                writeln!(events, "    /// `{name}` (spec/board.md §8.2).\n    pub const {}_{}: &str = \"{name}\";", const_name(noun), const_name(verb))?;
            }
        }
        if section == "10.2" {
            if let Some(key) = line.strip_prefix("- `mascc-board-test-").and_then(|r| r.split_once(':')).map(|(k, _)| k) {
                writeln!(controls, "/// The metadata entry `mascc-board-test-{key}` (spec/board.md §10.2 \"Test controls\").\npub const TEST_{}: &str = \"mascc-board-test-{key}\";", const_name(key))?;
            }
        }
    }
    if events.is_empty() || controls.is_empty() {
        return Err(format!("{}: no event types in §8.2 or no test controls in §10.2", spec.display()).into());
    }
    std::fs::write(out, format!("{controls}\n/// The event types of §8.2.\npub mod ev {{\n{events}}}\n"))?;
    Ok(())
}
