//! `mascc-bench <subcommand> [args…]`: the bench. One line per subcommand
//! (crates/bench/src/lib.rs has the modules).

use std::process::ExitCode;

fn run(r: Result<(), String>) -> ExitCode {
    match r {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    }
}

/// The live bench's result: an error is printed as the TypeScript bench prints a thrown one (`Error: …`), exit 1.
fn done(r: Result<(), String>) -> ExitCode {
    run(r.map_err(|e| format!("Error: {e}")))
}

/// A subcommand's exit code.
fn code(c: i32) -> ExitCode {
    ExitCode::from(c.clamp(0, 255) as u8)
}

fn usage() -> ExitCode {
    eprintln!("usage: mascc-bench <sim|live|report|trace record|trace scripted|trace replay|trace shim|land-speed> [args…]");
    ExitCode::from(2)
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let sub: Vec<&str> = args.iter().take(2).map(String::as_str).collect();
    match sub.as_slice() {
        ["sim", ..] => run(mascc_bench::run::main(&args[1..])), // the simulated sweep
        ["live", ..] => done(mascc_bench::live::main(&args[1..])), // the live sweep (Claude, Codex)
        ["report", ..] => done(mascc_bench::live::report_main(&args[1..])), // --report/--merge: report.md from saved runs
        ["trace", "record", ..] => code(mascc_bench::trace_record::main(&args[2..])), // record a command's mascc calls (mascc_conformance::record)
        ["trace", "scripted", ..] => code(mascc_bench::trace_scripted::main(&args[2..])), // the scripted golden traces
        ["trace", "replay", ..] => code(mascc_bench::trace_record::replay_main(&args[2..])), // replay traces (mascc_conformance::replay)
        ["trace", "shim", ..] => code(mascc_bench::trace_shim::main(&args[2..])), // the recorder in front of mascc
        ["land-speed", ..] => run(mascc_bench::land_speed::main(&args[1..])),
        _ => usage(),
    }
}
