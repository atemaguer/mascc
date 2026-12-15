//! Conformance: the golden traces in traces/ replay against MASCC_BIN with no differences (the replayer:
//! mascc_conformance::replay), and the trace tools themselves behave.

use std::fs;
use std::path::PathBuf;

use mascc_conformance::record::TraceRecorder;
use mascc_conformance::replay::{format_result, load_trace, replay, ReplayOptions};
use mascc_conformance::trace::normalize_output;
use mascc_conformance::*;
use regex::Regex;
use serde_json::json;

fn traces() -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(traces_dir())
        .map(|d| d.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| n.ends_with(".trace.json")).collect())
        .unwrap_or_default();
    names.sort();
    names
}

// TS: 'there are traces to replay'
#[test]
fn there_are_traces_to_replay() {
    let t = traces();
    assert!(t.len() >= 3, "traces in {}: {}", traces_dir().display(), t.join(", "));
}

/// TS: `replay ${name}: same warnings, findings, landing decisions and git effects` (one test per trace).
fn replays(name: &str) {
    let file = traces_dir().join(name);
    let t = load_trace(&file);
    assert!(traces_dir().join(&t.bundle).exists(), "bundle {}", t.bundle);
    let r = replay(&file, &ReplayOptions::default());
    assert_eq!(r.events, t.events.len());
    assert_eq!(r.hooks + r.commands, t.events.len());
    assert!(r.differences.is_empty(), "{}", format_result(&r));
}

#[test]
fn replay_claude_warn_sync_land() {
    replays("claude-warn-sync-land.trace.json");
}

#[test]
fn replay_codex_claude_reject() {
    replays("codex-claude-reject.trace.json");
}

#[test]
fn replay_sim_warn_check_seed2() {
    replays("sim-warn-check-seed2.trace.json");
}

// Every trace in traces/ has its test above.
#[test]
fn every_trace_has_a_replay_test() {
    let known = ["claude-warn-sync-land.trace.json", "codex-claude-reject.trace.json", "sim-warn-check-seed2.trace.json"];
    for t in traces() {
        assert!(known.contains(&t.as_str()), "add a replay test for {t} in tests/traces.rs");
    }
}

// TS: 'a trace holds no path of the machine it was recorded on'
#[test]
fn a_trace_holds_no_path_of_the_machine_it_was_recorded_on() {
    let tmp = std::env::temp_dir();
    let tmp_s = tmp.to_string_lossy().trim_end_matches('/').to_string();
    let real = tmp.canonicalize().unwrap().to_string_lossy().trim_end_matches('/').to_string();
    let home = std::env::var("HOME").unwrap();
    let checkout = checkout().to_string_lossy().into_owned();
    for name in traces() {
        let text = fs::read_to_string(traces_dir().join(&name)).unwrap();
        for p in [&tmp_s, &real, &home, &checkout] {
            assert!(!text.contains(p.as_str()), "{name} contains {p}");
        }
    }
}

// TS: 'normalization: times, durations and the state directory key differ between runs; other text does not'
#[test]
fn normalization_of_times_durations_and_the_state_directory_key() {
    assert_eq!(
        normalize_output(r#"{"ts_pre": 1794953460797, "firstTs": 1, "n": 3, "msg": "landed 12s ago in 340ms at 14:03:11"}"#),
        json!({"ts_pre": "<t>", "firstTs": "<t>", "n": 3, "msg": "landed <dur> in <dur> at <clock>"})
    );
    assert_eq!(normalize_output("data: <ROOT>/home/.mascc/repos/main-bced44b88e09\n"), json!("data: <ROOT>/home/.mascc/repos/<key>\n"));
    assert_eq!(normalize_output("txn #3 → 52fe1a6"), json!("txn #3 → 52fe1a6"));
    // Store revisions depend on how many store transactions ran (a lease renewal, say): normalized like times.
    assert_eq!(
        normalize_output(r#"{"revision": 41, "asOf": 41, "began_rev": 3, "rev_pre": 7, "lease_rev": null, "revisions": 2}"#),
        json!({"revision": "<rev>", "asOf": "<rev>", "began_rev": "<rev>", "rev_pre": "<rev>", "lease_rev": null, "revisions": 2})
    );
    // The store's schema and the log's format are the build's, not its answer: a schema bump breaks no trace.
    assert_eq!(
        normalize_output(r#"{"db": {"schema_version": 19}, "store_schema": 19, "log_format": "mascc-log/1", "logFormat": 1, "schemaVersion": null, "version": 3}"#),
        json!({"db": {"schema_version": "<version>"}, "store_schema": "<version>", "log_format": "<version>", "logFormat": "<version>", "schemaVersion": null, "version": 3})
    );
}

// TS: 'the recorder wraps hook settings: env for the shim, the shim in place of the CLI'. The Rust build's hook command
// names the mascc binary (TS: node and cli.js); the shim is `mascc-bench trace shim`.
#[test]
fn the_recorder_wraps_hook_settings() {
    let root = tempfile::Builder::new().prefix("mascc-trace-wrap-").tempdir().unwrap();
    let shim = vec!["/opt/mascc/bin/mascc-bench".to_string(), "trace".into(), "shim".into()];
    let rec = TraceRecorder::new(root.path(), shim);
    let cli = "/opt/mascc/bin/mascc";
    let settings = to_json(&json!({"hooks": {"PreToolUse": [{"matcher": "*", "hooks": [{"type": "command",
        "command": format!("MASCC_HOOK=1 '{cli}' hook --agent claude-code"), "timeout": 10}]}]}}));
    let wrapped: serde_json::Value = serde_json::from_str(&rec.wrap_hook_settings(&format!("# a comment line\n{settings}"), cli)).unwrap();
    let c = wrapped["hooks"]["PreToolUse"][0]["hooks"][0]["command"].as_str().unwrap().to_string();
    assert!(c.contains("'/opt/mascc/bin/mascc-bench' 'trace' 'shim' hook"), "{c}");
    assert!(!c.contains(&format!("{cli}'")), "{c}");
    assert!(Regex::new(r"^BENCH_TRACE_DIR='[^']+' BENCH_TRACE_ROOT='[^']+' BENCH_TRACE_T0='\d+' MASCC_HOOK=1 ").unwrap().is_match(&c), "{c}");
    let dir: PathBuf = rec.dir.clone();
    rec.discard();
    assert!(!dir.exists());
}
