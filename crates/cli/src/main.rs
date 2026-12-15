//! mascc hosts board and task commands (feature board) and stig (feature awareness).
//! All builds include version and help.

// Command code reads store rows into tuples.
#![allow(clippy::type_complexity)]

#[cfg(feature = "awareness")]
mod args;
#[cfg(feature = "board")]
mod board;
#[cfg(feature = "awareness")]
mod cmd;
#[cfg(feature = "awareness")]
mod context;
#[cfg(feature = "awareness")]
mod format;
#[cfg(feature = "awareness")]
mod git;
mod version;

use std::io::Write;

/// An internal error: printed as `mascc: <message>`, exit 1.
#[cfg(feature = "awareness")]
#[derive(Debug)]
pub enum Error {
    Store(mascc_stig_store::StoreError),
    Policy(mascc_stig_core::PolicyError),
    Io(std::io::Error),
    Msg(String),
}

#[cfg(feature = "awareness")]
impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Store(e) => write!(f, "{e}"),
            Error::Policy(e) => write!(f, "{e}"),
            Error::Io(e) => write!(f, "{e}"),
            Error::Msg(m) => f.write_str(m),
        }
    }
}

#[cfg(feature = "awareness")]
impl From<mascc_stig_store::StoreError> for Error {
    fn from(e: mascc_stig_store::StoreError) -> Self {
        Error::Store(e)
    }
}
#[cfg(feature = "awareness")]
impl From<rusqlite_error::Error> for Error {
    fn from(e: rusqlite_error::Error) -> Self {
        Error::Store(e.into())
    }
}
#[cfg(feature = "awareness")]
impl From<mascc_stig_core::PolicyError> for Error {
    fn from(e: mascc_stig_core::PolicyError) -> Self {
        Error::Policy(e)
    }
}
#[cfg(feature = "awareness")]
impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Error::Io(e)
    }
}

#[cfg(feature = "awareness")]
mod rusqlite_error {
    pub use mascc_stig_store::rusqlite::Error;
}

#[cfg(feature = "awareness")]
pub type Result<T> = std::result::Result<T, Error>;

// Keep dispatch and help in sync, including builds with only one family.
const GROUPS: &[(&str, &[(&str, &str)])] = &[
    #[cfg(feature = "board")]
    ("Coordinate agents and people on a board (no Git required)", &[
        ("board", "Start a board server, exchange messages and follow threads"),
        ("task", "Plan dependencies, claim ready tasks and report outcomes"),
    ]),
    #[cfg(feature = "awareness")]
    ("Track shared files with stig (Git repository)", &[
        ("setup", "Enable stig for this repository and configure hooks"),
        ("hook", "Read a JSON event from a custom agent, Claude Code or Codex"),
        ("worktree", "Create a Git worktree for an agent"),
        ("workspace", "Create, inspect and manage agent workspaces"),
        ("status", "See who is working where and what is waiting to land"),
        ("sessions", "List agent sessions"),
        ("state", "Compare work with its target and inspect landing progress"),
        ("contention", "Find files and symbols that multiple agents are using"),
        ("diff", "Inspect other agents' changes to a file or symbol"),
        ("findings", "Read queued warnings for one or all open transactions"),
        ("check", "Check for conflicts and stale reads"),
        ("prepare", "Mark this workspace's changes as ready to land"),
        ("land", "Validate and merge changes into the integration branch"),
        ("abort", "End a transaction without landing its changes"),
    ]),
    #[cfg(feature = "awareness")]
    ("Inspect activity and configure stig", &[
        ("log", "Show tool calls across workspaces in time order"),
        ("events", "List or follow repository events in revision order"),
        ("metrics", "Export transaction and summary metrics as JSON or CSV"),
        ("history", "Check recorded transactions for dependency cycles"),
        ("policy", "Show the effective policy or test it against paths"),
        ("test-status", "Explain whether a shell command counts as a passing test"),
        ("trace", "Trace file access on Linux or parse an existing trace"),
        ("debug", "Capture and inspect raw hook events"),
        ("store", "Locate the repository's store or state directory"),
        ("uninstall", "Remove agent and Git hooks"),
    ]),
    #[cfg(feature = "awareness")]
    ("Run stig services and coordinate across machines", &[
        ("serve", "Serve the repository's store to hooks and SDK clients"),
        ("daemon", "Run automatic transaction and landing checks"),
        ("branch", "Publish, fetch or check branch summaries"),
        ("sync", "Exchange event logs through a shared Git remote"),
        ("gateway", "Relay sandbox requests to the coordinator and Git remote"),
    ]),
    ("Build information", &[
        ("version", "Show the version, commit, target, features and Git details"),
    ]),
];

fn commands() -> impl Iterator<Item = &'static (&'static str, &'static str)> {
    GROUPS.iter().flat_map(|(_, group)| group.iter())
}

fn usage() -> String {
    let width = commands().map(|(c, _)| c.len()).max().unwrap_or(0);
    let mut out = String::from("usage: mascc <command> [options]\n\nmascc — Multi-agent System Concurrency and Coordination\n");
    for (title, group) in GROUPS {
        out.push_str(&format!("\n{title}\n"));
        for (name, summary) in *group {
            out.push_str(&format!("  {name:<width$}  {summary}\n"));
        }
    }
    out.push_str("\nRun `mascc <command> --help` for command options.\n");
    out
}

fn main() {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    // A process that runs for long closes what its parent leaked into it (a pipe the parent's other thread was making
    // as it started us): holding it, it would keep that pipe's reader from EOF for as long as it runs.
    #[cfg(feature = "awareness")]
    if long_lived(&argv) {
        mascc_stig_git::child::drop_inherited();
    }
    // The board needs nothing of awareness, not even its git version check.
    #[cfg(feature = "board")]
    if let Some(family @ ("board" | "task")) = argv.first().map(String::as_str) {
        if family == "board" && argv.get(1).map(String::as_str) == Some("serve") {
            board::child::drop_inherited();
        }
        let code = if family == "board" { board::run(&argv[1..]) } else { board::task::run(&argv[1..]) };
        let _ = std::io::stdout().flush();
        std::process::exit(code);
    }
    #[cfg(feature = "awareness")]
    awareness_main(argv);
    #[cfg(not(feature = "awareness"))]
    {
        let code = run(&argv);
        let _ = std::io::stdout().flush();
        std::process::exit(code);
    }
}

/// The commands that run until stopped, or in the background: servers, gateways, the background runners.
#[cfg(feature = "awareness")]
fn long_lived(argv: &[String]) -> bool {
    let a = |i: usize| argv.get(i).map(String::as_str);
    matches!(a(0), Some("serve" | "daemon" | "gateway"))
        || (a(0) == Some("workspace") && argv.iter().any(|x| x == "--background"))
}

#[cfg(feature = "awareness")]
fn awareness_main(argv: Vec<String>) {
    let started = mascc_stig_hooks::hook::Started::now();
    // Run by git as `git-remote-mascc <remote> <url>` (a link to this binary): the remote helper.
    let me = std::env::args().next().unwrap_or_default();
    // `mascc remote-helper <remote> <url>` is the same (not in the command list: git runs it, not people).
    let helper = std::path::Path::new(&me).file_name().is_some_and(|n| n == "git-remote-mascc");
    if helper || argv.first().map(String::as_str) == Some("remote-helper") {
        let code = mascc_stig_server::gateway::helper::run(if helper { &argv } else { &argv[1..] });
        let _ = std::io::stdout().flush();
        std::process::exit(code);
    }
    // The hook first: it runs at every tool call of every agent, so nothing else is set up for it.
    if argv.first().map(String::as_str) == Some("hook") {
        if argv[1..].iter().any(|a| matches!(a.as_str(), "-h" | "--help")) {
            print!("{}", include_str!("../help/hook.txt"));
            return;
        }
        let code = mascc_stig_hooks::hook::run(&argv[1..], &started);
        let _ = std::io::stdout().flush();
        // A landing this process made (the background runner run in the hook): its work states, after the answer.
        mascc_stig_check::state::settle(STATE_SETTLE);
        std::process::exit(code);
    }
    let code = run(&argv);
    let _ = std::io::stdout().flush();
    // The work states a landing of this process queued (mascc-stig-check `state::queue`): recorded after the command's
    // answer is out, before the process ends. Nothing queued: no wait.
    mascc_stig_check::state::settle(STATE_SETTLE);
    std::process::exit(code);
}

/// How long an exiting process waits for the work states it queued.
#[cfg(feature = "awareness")]
const STATE_SETTLE: std::time::Duration = std::time::Duration::from_secs(120);

fn run(argv: &[String]) -> i32 {
    let Some(cmd) = argv.first().map(String::as_str).filter(|c| !c.is_empty()) else {
        print!("{}", usage());
        return 1;
    };
    if matches!(cmd, "--help" | "-h" | "help") {
        print!("{}", usage());
        return 0;
    }
    // The version and the commit it was built from (a release's binary and its SDK tarball name the same commit).
    if matches!(cmd, "--version" | "-V") {
        println!("mascc {} ({})", env!("CARGO_PKG_VERSION"), env!("MASCC_BUILD_REV"));
        return 0;
    }
    // Needs no git, and reports the one it finds.
    if cmd == "version" {
        return version::run(&argv[1..]);
    }
    if cmd == "board" || cmd == "task" {
        eprintln!("mascc: this mascc was built without the board (cargo feature `board`)");
        return 1;
    }
    if !commands().any(|(c, _)| *c == cmd) {
        eprint!("mascc: unknown command '{cmd}'\n\n{}", usage());
        return 1;
    }
    #[cfg(not(feature = "awareness"))]
    unreachable!("no awareness command in this build: {cmd}");
    // Every command but these needs a git new enough for mascc (spec/cli.md "Requirements"); help is always shown.
    #[cfg(feature = "awareness")]
    let help = argv[1..].iter().any(|a| a == "--help" || a == "-h");
    #[cfg(feature = "awareness")]
    if !help && !matches!(cmd, "uninstall" | "test-status" | "store") {
        if let Err(e) = mascc_stig_git::version::require() {
            eprintln!("mascc: {e}");
            // `workspace attach` is a host's call: exit 2 (setup), and with --json the reason as JSON too, so that it
            // doesn't attach and later tell the agent.
            if cmd == "workspace" && argv.get(1).map(String::as_str) == Some("attach") {
                if argv.iter().any(|a| a == "--json") {
                    println!("{}", serde_json::json!({ "error": e.to_string() }));
                }
                return 2;
            }
            return 1;
        }
    }
    #[cfg(feature = "awareness")]
    match cmd::run(cmd, &argv[1..]) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("mascc: {e}");
            if matches!(e, Error::Policy(_)) { 2 } else { 1 }
        }
    }
}
