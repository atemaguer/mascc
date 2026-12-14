//! The binary's dispatch: usage, unknown commands, and native help.

use std::process::Command;

/// Runs the binary in an empty directory outside any repository: every command is native now, so running `land` (or
/// anything that writes) from the crate dir would act on the workspace the tests run in (it once landed one).
fn mascc(args: &[&str]) -> (i32, String, String) {
    static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!("mascc-cli-test-{}-{}", std::process::id(), N.fetch_add(1, std::sync::atomic::Ordering::SeqCst)));
    std::fs::create_dir_all(&dir).unwrap();
    let o = Command::new(env!("CARGO_BIN_EXE_mascc")).args(args).current_dir(&dir).env("GIT_CEILING_DIRECTORIES", std::env::temp_dir()).env("NO_COLOR", "1").output().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    (o.status.code().unwrap_or(-1), String::from_utf8_lossy(&o.stdout).into(), String::from_utf8_lossy(&o.stderr).into())
}

#[test]
fn usage() {
    let want = include_str!("../help/_usage.txt");
    assert_eq!(mascc(&["--help"]), (0, want.to_string(), String::new()));
    assert_eq!(mascc(&["help"]).0, 0);
    assert_eq!(mascc(&[]), (1, want.to_string(), String::new()));
}

#[test]
fn unknown_commands() {
    let (code, out, err) = mascc(&["nope"]);
    assert_eq!((code, out.as_str()), (1, ""));
    assert_eq!(err, format!("mascc: unknown command 'nope'\n\n{}", include_str!("../help/_usage.txt")));
}

#[test]
fn command_help() {
    let (code, out, _) = mascc(&["land", "--help"]);
    assert_eq!(code, 0);
    assert!(out.starts_with("usage: mascc land"));
}

#[test]
fn hook_help_reads_stdin_as_an_event() {
    // `hook --help` reads stdin as an event (native since R2): empty stdin is no event, and a hook never fails
    assert_eq!(mascc(&["hook", "--help"]), (0, String::new(), String::new()));
}

#[test]
fn bad_options_print_usage() {
    let (code, _, err) = mascc(&["sessions", "--bogus"]);
    assert_eq!(code, 1);
    assert!(err.starts_with("mascc sessions: Unknown option '--bogus'\n\nusage: mascc sessions"));
}
