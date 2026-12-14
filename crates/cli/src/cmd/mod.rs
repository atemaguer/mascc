//! The commands.

pub mod branch;
pub mod check;
pub mod history;
pub mod debug;
pub mod events;
pub mod state;
pub mod log;
pub mod metrics;
pub mod policy;
pub mod sessions;
pub mod setup;
pub mod status;
pub mod presence;
pub mod findings;
pub mod store;
pub mod sync;
pub mod uninstall;
pub mod workspace;
pub mod worktree;
// R4 (landing)
pub mod land;
pub mod prepare;
pub mod abort;
pub mod daemon;
pub mod test_status;
pub mod trace;
// ---- keep this line between R4 and R5 ----
// R5 (live)
pub mod diff;
pub mod contention;
// R6 (serve)
pub mod serve;
pub mod gateway;

/// The commands that read the state of the workspace they run in: in a clone, its state is published first, so the
/// coordinator reads what is on disk now (a clone's state reaches mascc only through what it publishes).
const READ_HERE: &[&str] = &["check", "land", "prepare", "abort", "diff", "status", "contention", "daemon"];

/// In a clone, publish its state now.
fn publish_here() {
    let Some(repo) = mascc_stig_git::find_repo(mascc_stig_hooks::context::cwd()) else { return };
    if let Some(ws) = mascc_stig_git::kinds::here_at(&repo.workspace_root.to_string_lossy()) {
        if let Some(ctx) = mascc_stig_hooks::context::resolve_context(&repo.workspace_root).filter(|c| c.is_enabled()) {
            mascc_stig_hooks::workspace::publish(&ctx, &ws, None, true);
        }
    }
}

pub fn run(cmd: &str, args: &[String]) -> crate::Result<i32> {
    if READ_HERE.contains(&cmd) && !args.iter().any(|a| a == "--help" || a == "-h") {
        publish_here();
    }
    match cmd {
        "check" => check::run(args),
        "branch" => branch::run(args),
        "policy" => policy::run(args),
        "sessions" => sessions::run(args),
        "metrics" => metrics::run(args),
        "log" => log::run(args),
        "events" => events::run(args),
        "state" => state::run(args),
        "status" => status::run(args),
        "findings" => findings::run(args),
        "store" => store::run(args),
        "sync" => sync::run(args),
        "history" => history::run(args),
        "setup" => setup::run(args),
        "uninstall" => uninstall::run(args),
        "worktree" => worktree::run(args),
        "workspace" => workspace::run(args),
        "gateway" => gateway::run(args),
        "debug" => debug::run(args),
        // R4 (landing)
        "land" | "prepare" => {
            let code = if cmd == "land" { land::run(args) } else { prepare::run(args) }?;
            if code == 0 && !args.iter().any(|a| a == "--help" || a == "-h") {
                sync::push_after(cmd, args);
            }
            Ok(code)
        }
        "abort" => abort::run(args),
        "daemon" => daemon::run(args),
        "test-status" => test_status::run(args),
        "trace" => trace::run(args),
        // ---- keep this line between R4 and R5 ----
        // R5 (live)
        "diff" => diff::run(args),
        "contention" => contention::run(args),
        "serve" => serve::run(args),
        _ => unreachable!("not in COMMANDS: {cmd}"),
    }
}

/// Write to stdout, ignoring a closed pipe (`mascc log | head`).
pub fn out(s: &str) {
    use std::io::Write;
    let _ = std::io::stdout().write_all(s.as_bytes());
}
