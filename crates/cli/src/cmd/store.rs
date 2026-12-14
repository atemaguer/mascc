//! mascc store path (spec/gaps.md U1): where this repository's store is, or
//! would be. Creates nothing, needs no `mascc setup`.

use super::out;
use crate::args::{flag, parse_cli, Cli};
use crate::context::{cwd, resolve_context};

const USAGE: &str = include_str!("../../help/store.txt");

pub fn run(args: &[String]) -> crate::Result<i32> {
    let p = match parse_cli("store", args, &[flag("dir"), flag("json")], USAGE, true) {
        Cli::Exit(c) => return Ok(c),
        Cli::Run(p) => p,
    };
    if p.positionals.first().map(String::as_str) != Some("path") || p.positionals.len() > 1 {
        let what = if p.positionals.is_empty() { "expected a subcommand".to_string() } else { format!("unknown subcommand '{}'", p.positionals.join(" ")) };
        eprint!("mascc store: {what}\n\n{USAGE}");
        return Ok(1);
    }
    let Some(ctx) = resolve_context(&cwd()) else {
        eprintln!("mascc: not inside a git repository");
        return Ok(1);
    };
    if p.flag("json") {
        let v = serde_json::json!({
            "store": ctx.db_path.to_string_lossy(),
            "dir": ctx.data_dir.to_string_lossy(),
            "enabled": ctx.is_enabled(),
            "socket": mascc_stig_hooks::serve::socket_path(&ctx.data_dir).to_string_lossy(),
            // The same socket: the name the SDKs read since the gRPC service had a socket of its own.
            "grpcSocket": mascc_stig_hooks::serve::socket_path(&ctx.data_dir).to_string_lossy(),
        });
        out(&format!("{v}\n"));
        return Ok(0);
    }
    out(&format!("{}\n", if p.flag("dir") { ctx.data_dir.display() } else { ctx.db_path.display() }));
    Ok(0)
}
