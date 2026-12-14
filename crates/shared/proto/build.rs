//! Generate the Rust code of proto/mascc/v1 and proto/mascc/board/v1 with the protoc of the protoc-bin-vendored
//! crate: `cargo build` needs no protoc (or buf) on the machine.

use std::path::PathBuf;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let root = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR")?).join("../../../proto");
    // google/rpc/status.proto (vendored from googleapis): the error detail's envelope.
    let files: Vec<PathBuf> =
        ["mascc/v1/txn", "mascc/v1/error", "mascc/v1/watch", "mascc/v1/events", "mascc/v1/mascc", "google/rpc/status"].iter().map(|f| root.join(format!("{f}.proto"))).collect();
    for f in &files {
        println!("cargo:rerun-if-changed={}", f.display());
    }
    let protoc = protoc_bin_vendored::protoc_bin_path()?;
    let include = protoc_bin_vendored::include_path()?;
    let out = PathBuf::from(std::env::var("OUT_DIR")?);
    let mut config = tonic_prost_build::Config::new();
    config.protoc_executable(&protoc);
    tonic_prost_build::configure()
        .file_descriptor_set_path(out.join("mascc_v1_descriptor.bin"))
        .compile_with_config(config, &files, &[root.clone(), include.clone()])?;
    // mascc.board.v1 (proto/mascc/board/v1, spec/board.md): the board, a package of its own that imports nothing of
    // mascc.v1, with its own descriptor set.
    let board: Vec<PathBuf> = ["error", "types", "events", "board"].iter().map(|f| root.join(format!("mascc/board/v1/{f}.proto"))).collect();
    for f in &board {
        println!("cargo:rerun-if-changed={}", f.display());
    }
    let mut config = tonic_prost_build::Config::new();
    config.protoc_executable(protoc);
    tonic_prost_build::configure()
        .file_descriptor_set_path(out.join("mascc_board_v1_descriptor.bin"))
        .compile_with_config(config, &board, &[root, include])?;
    Ok(())
}
