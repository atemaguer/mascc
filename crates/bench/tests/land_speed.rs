//! `mascc land` validates a branch of ~30 changed test files importing a names.ts-style module in seconds.
//! Runs this checkout's target/release/mascc (build it
//! first: `cargo build --release`), in a temporary repository.
//!
//! What the landing finds is checked in the default run. How long it takes is a performance check, so it is
//! `#[ignore]`d: a busy machine (load 30 to 200 on the shared one) makes it fail without a regression. Run it on a
//! quiet machine: `cargo test --release -p mascc-bench --test land_speed -- --ignored` (crates/README.md, "Tests that
//! measure speed").

use mascc_bench::land_speed::{build_land_speed_repo, default_cli, time_dry_run, DryRun, Options};

fn dry_run_of_a_30_file_branch() -> DryRun {
    assert!(default_cli().exists(), "build the release binary first: cargo build --release ({})", default_cli().display());
    let r = build_land_speed_repo(&Options { files: 30, lines: 40, ..Options::default() }).unwrap();
    let run = time_dry_run(&r, &[], None);
    r.cleanup();
    let run = run.unwrap();
    assert_eq!(run.result, "rejected", "{run:?}");
    let stale: Vec<&String> = run.findings.iter().filter(|f| f.starts_with("read_version_mismatch:")).collect();
    // f0, f5, …: label() called the old way; f3, f10, …: MODE.file, which the peer removed; all: LIMITS.maxFiles changed.
    assert!(
        stale.iter().any(|f| f.contains("`label`")) && stale.iter().any(|f| f.contains("MODE")) && stale.iter().any(|f| f.contains("LIMITS.maxFiles")),
        "{:?}",
        &stale[..stale.len().min(5)]
    );
    run
}

#[test]
fn land_dry_run_of_a_30_file_branch_on_a_names_module_still_finds_the_stale_reads() {
    dry_run_of_a_30_file_branch();
}

/// A speed check for a quiet machine (see the top of this file).
#[test]
#[ignore = "speed: run on a quiet machine with --ignored"]
fn land_dry_run_of_a_30_file_branch_on_a_names_module_takes_seconds() {
    let run = dry_run_of_a_30_file_branch();
    // About 4 s on a quiet laptop.
    assert!(run.seconds < 30.0, "land --dry-run took {:.1} s", run.seconds);
}
