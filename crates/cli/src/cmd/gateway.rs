//! mascc gateway (spec/grpc.md "Gateways"): mascc-stig-server's gateway, a sandbox's one link out. The git remote helper
//! (`git-remote-mascc`, `mascc remote-helper`) is dispatched in main.rs.

use crate::args::{parse_cli, string, Cli};

const USAGE: &str = include_str!("../../help/gateway.txt");

pub fn run(args: &[String]) -> crate::Result<i32> {
    let p = match parse_cli("gateway", args, &[string("config")], USAGE, false) {
        Cli::Exit(c) => return Ok(if c == 0 { 0 } else { 2 }),
        Cli::Run(p) => p,
    };
    let Some(config) = p.str("config") else {
        eprint!("mascc gateway: name the configuration file: --config <file>\n\n{USAGE}");
        return Ok(2);
    };
    Ok(mascc_stig_server::gateway::run(std::path::Path::new(config)))
}
