//! mascc serve (spec/grpc.md): mascc-stig-server's server for this repository's store; with `--listen`, also over TCP with
//! TLS and tokens for clients on other machines. `--tls-init` and `--token-add` prepare that and exit.

use crate::args::{flag, parse_cli, string, Cli};
use std::path::PathBuf;
use std::time::Duration;

const USAGE: &str = include_str!("../../help/serve.txt");

fn positive(p: &crate::args::Parsed, name: &str) -> Result<Option<u64>, String> {
    match p.str(name) {
        None => Ok(None),
        Some(v) => v.trim().parse::<u64>().ok().filter(|n| *n > 0).map(Some).ok_or_else(|| format!("mascc serve: --{name} must be a positive integer, got '{v}'")),
    }
}

/// The state directory of the repository here (it must be enabled).
fn state_dir() -> Result<PathBuf, i32> {
    let Some(ctx) = mascc_stig_git::context::RepoContext::resolve(&mascc_stig_git::context::cwd()) else {
        eprintln!("mascc: not inside a git repository");
        return Err(1);
    };
    if !ctx.is_enabled() {
        eprintln!("mascc: not enabled for this repo (run `mascc setup`)");
        return Err(mascc_stig_server::EXIT_NOT_ENABLED);
    }
    Ok(ctx.data_dir)
}

pub fn run(args: &[String]) -> crate::Result<i32> {
    let opts = [
        string("history"),
        string("tick"),
        string("exit-with"),
        string("grpc"),
        string("listen"),
        string("tls-cert"),
        string("tls-key"),
        string("tokens"),
        flag("tls-init"),
        string("tls-names"),
        string("token-add"),
        flag("gateway"),
    ];
    let p = match parse_cli("serve", args, &opts, USAGE, false) {
        Cli::Exit(c) => return Ok(if c == 0 { 0 } else { 2 }),
        Cli::Run(p) => p,
    };
    if p.flag("tls-init") {
        let dir = match state_dir() {
            Ok(d) => d,
            Err(c) => return Ok(c),
        };
        let extra: Vec<String> = p.str("tls-names").map(|n| n.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect()).unwrap_or_default();
        return Ok(match mascc_stig_server::tls::init(&dir, &mascc_stig_server::tls::default_names(&extra)) {
            Ok(i) if i.created => {
                println!("{}", i.cert.display());
                eprintln!("mascc serve: made a self-signed certificate for {} (key: {}); give clients the certificate as their CA (MASCC_CA)", i.names.join(", "), i.key.display());
                0
            }
            Ok(i) => {
                println!("{}", i.cert.display());
                eprintln!("mascc serve: the certificate and key were there already (kept): {}", i.key.display());
                0
            }
            Err(e) => {
                eprintln!("mascc serve: {e}");
                1
            }
        });
    }
    if let Some(user) = p.str("token-add") {
        let dir = match state_dir() {
            Ok(d) => d,
            Err(c) => return Ok(c),
        };
        let path = p.str("tokens").map(PathBuf::from).unwrap_or_else(|| mascc_stig_server::tokens::default_path(&dir));
        let gateway = p.flag("gateway");
        return Ok(match mascc_stig_server::tokens::add(&path, user, gateway) {
            Ok(t) => {
                println!("{t}");
                let what = if gateway { "gateway token" } else { "token" };
                eprintln!("mascc serve: a new {what} for {} in {} (a running server reads it within a tick)", user.trim(), path.display());
                0
            }
            Err(e) => {
                eprintln!("mascc serve: {e}");
                1
            }
        });
    }
    let mut o = mascc_stig_server::ServeOptions::new(mascc_stig_git::context::cwd());
    let parsed = (|| -> Result<(), String> {
        if let Some(n) = positive(&p, "history")? {
            o.history = n as usize;
        }
        if let Some(n) = positive(&p, "tick")? {
            o.tick = Duration::from_millis(n);
        }
        if let Some(n) = positive(&p, "exit-with")? {
            o.exit_with = Some(n as i32);
        }
        if let Some(a) = p.str("grpc") {
            let a = mascc_proto::Address::parse(a).map_err(|e| format!("mascc serve: --grpc: {e}"))?;
            if a.is_tcp() {
                return Err("mascc serve: --grpc takes unix:<path>; TCP is --listen <host>:<port>".into());
            }
            o.address = Some(a);
        }
        if let Some(a) = p.str("listen") {
            let a = mascc_proto::Address::parse(a).map_err(|e| format!("mascc serve: --listen: {e}"))?;
            if !a.is_tcp() {
                return Err("mascc serve: --listen takes <host>:<port> (TCP with TLS)".into());
            }
            o.listen = Some(a);
        }
        for (name, slot) in [("tls-cert", &mut o.tls_cert), ("tls-key", &mut o.tls_key), ("tokens", &mut o.tokens)] {
            if let Some(v) = p.str(name) {
                *slot = Some(mascc_stig_core::home::resolve(std::path::Path::new(v)));
            }
        }
        if p.flag("gateway") {
            return Err("mascc serve: --gateway goes with --token-add".into());
        }
        if o.listen.is_none() && (o.tls_cert.is_some() || o.tls_key.is_some() || o.tokens.is_some()) {
            return Err("mascc serve: --tls-cert, --tls-key and --tokens go with --listen".into());
        }
        Ok(())
    })();
    if let Err(m) = parsed {
        eprint!("{m}\n\n{USAGE}");
        return Ok(2);
    }
    Ok(mascc_stig_server::run(o))
}
