//! The mascc bench: the modules behind the subcommands of the `mascc-bench` binary (src/main.rs; usage in
//! bench/README.md). The trace format, its recorder and replayer are in mascc-conformance (`trace`, `record`,
//! `replay`).

pub mod branches; // --workload branches: coordination between branches (the outer level)
pub mod dup; // how often parallel works duplicated each other, from a copy of a store (examples/dup_count.rs)
pub mod land_speed;
pub mod prng;
pub mod pressure; // replaying recorded notifications through the proposed pressure score (examples/pressure_replay.rs)
pub mod run; // the sim's aggregation, reports and command line
pub mod sandboxes; // --workspaces sandbox: the run's coordinator, gateway and sandboxes
pub mod sim;
pub mod text; // the text workloads (--workload text, mixed)
pub mod workload;
pub mod live; // the live sweep, its reports (--report, --merge) and --dry-run
pub mod live_agent; // the agent processes (Claude, Codex)
pub mod live_report; // the headline summaries; JavaScript number formatting
pub mod trace_record; // the command line that records a command's mascc calls into a trace
pub mod trace_scripted; // the scripted golden traces
pub mod trace_shim; // the recorder in front of mascc
pub mod transcripts; // what the model saw
pub mod waste; // wasted work and time to awareness

/// The value of `MASCC_TEST_TIERS` for the mascc processes the bench runs: `off` (warnings delivered as before the
/// tiers: the bench's scripted agents act on each warning at their next call and have no digest of their own), unless
/// `BENCH_TIERS=on` asks to measure the tiers.
pub fn tiers_env() -> &'static str {
    if std::env::var("BENCH_TIERS").is_ok_and(|v| v == "on") {
        ""
    } else {
        "off"
    }
}
