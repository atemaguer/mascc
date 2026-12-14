//! The git remote helper for `mascc::<socket>` URLs (spec/grpc.md "Gateways", "Git"): `mascc remote-helper <remote>
//! <socket>`, or the mascc binary run as `git-remote-mascc` (git runs `git-remote-mascc <remote> <socket>` for a remote
//! URL `mascc::<socket>`).
//!
//! It speaks git's remote helper protocol (gitremote-helpers(7)) with the `connect` capability only: when git asks
//! to connect to `git-upload-pack` (fetch) or `git-receive-pack` (push), the helper connects to the sandbox's
//! gateway socket, asks for that service ([`super::git`]), and then passes bytes both ways until the service ends.
//! It never opens a network connection: the socket is the sandbox's only link out.

use std::io::{BufRead, BufReader, Read, Write};
use std::path::PathBuf;

use super::git::{valid_protocol, MAGIC, SERVICES};

/// Exit code when the gateway can't be reached or refuses (git's own for a fatal error).
const FATAL: i32 = 128;

/// The socket an URL names: `<path>`, `unix:<path>` or `mascc::<path>` (git gives the part after `mascc::`).
pub fn socket_of(url: &str) -> Option<PathBuf> {
    let u = url.trim();
    let u = u.strip_prefix("mascc::").unwrap_or(u);
    let u = u.strip_prefix("unix:").unwrap_or(u);
    (!u.is_empty()).then(|| PathBuf::from(u))
}

fn fatal(msg: &str) -> i32 {
    eprintln!("fatal: mascc: {msg}");
    FATAL
}

/// Run the helper: `args` are git's (`<remote> <url>`). Reads git's commands on stdin.
pub fn run(args: &[String]) -> i32 {
    if args.iter().any(|a| a == "-h" || a == "--help") {
        print!("{}", USAGE);
        return 0;
    }
    let Some(url) = args.get(1).or(args.first()) else {
        eprint!("mascc remote-helper: git runs it with the remote's name and its URL\n\n{USAGE}");
        return 2;
    };
    let Some(socket) = socket_of(url) else {
        return fatal(&format!("{url:?} names no gateway socket (a remote URL is mascc::<socket path>)"));
    };
    let mut input = BufReader::new(std::io::stdin());
    let mut out = std::io::stdout();
    loop {
        let mut line = String::new();
        if input.read_line(&mut line).unwrap_or(0) == 0 {
            return 0;
        }
        let line = line.trim_end();
        if line.is_empty() {
            return 0;
        }
        if line == "capabilities" {
            let _ = out.write_all(b"connect\n\n");
            let _ = out.flush();
            continue;
        }
        if let Some(service) = line.strip_prefix("connect ") {
            return connect(&socket, service.trim(), input, out);
        }
        return fatal(&format!("git asked for `{line}`: this helper only connects (fetch and push through the gateway)"));
    }
}

/// Connect to `service` through the gateway, tell git, and pass bytes both ways.
fn connect(socket: &std::path::Path, service: &str, input: impl Read + Send + 'static, mut out: std::io::Stdout) -> i32 {
    if !SERVICES.contains(&service) {
        return fatal(&format!("git asked for {service}: the gateway relays {} only", SERVICES.join(" and ")));
    }
    let stream = match mascc_stig_hooks::serve::connect(socket) {
        Ok(s) => s,
        Err(e) => {
            let why = match e.kind() {
                std::io::ErrorKind::NotFound => "there is no socket there".to_string(),
                std::io::ErrorKind::ConnectionRefused => "nothing listens there (the gateway is not running)".to_string(),
                _ => e.to_string(),
            };
            return fatal(&format!(
                "can't reach the gateway at {}: {why}. This sandbox reaches the shared remote only through its gateway \
                 (`mascc gateway`, run by the operator outside the sandbox): ask the operator to start it, or to mount \
                 its socket here",
                socket.display()
            ));
        }
    };
    let protocol = std::env::var("GIT_PROTOCOL").ok().filter(|p| valid_protocol(p));
    let request = match &protocol {
        Some(p) => format!("{MAGIC} {service} {p}\n"),
        None => format!("{MAGIC} {service}\n"),
    };
    let mut w = match stream.try_clone() {
        Ok(w) => w,
        Err(e) => return fatal(&format!("the gateway socket: {e}")),
    };
    if let Err(e) = w.write_all(request.as_bytes()) {
        return fatal(&format!("the gateway at {} closed the connection: {e}", socket.display()));
    }
    // The answer: one line, read a byte at a time (what follows is the service's).
    let mut r = stream;
    let mut answer = Vec::new();
    let mut b = [0u8; 1];
    while answer.len() < 4096 {
        match r.read(&mut b) {
            Ok(1) if b[0] == b'\n' => break,
            Ok(1) => answer.push(b[0]),
            _ => return fatal(&format!("the gateway at {} closed the connection before it answered", socket.display())),
        }
    }
    let answer = String::from_utf8_lossy(&answer).to_string();
    if answer != "ok" {
        let why = answer.strip_prefix("error ").unwrap_or(&answer);
        return fatal(&format!("the gateway at {} refused {service}: {why}", socket.display()));
    }
    // Connected: an empty line tells git, and from now on stdin and stdout are the service's.
    if out.write_all(b"\n").and_then(|()| out.flush()).is_err() {
        return FATAL;
    }
    let mut input = input;
    std::thread::spawn(move || {
        let _ = std::io::copy(&mut input, &mut w);
        let _ = w.shutdown(std::net::Shutdown::Write);
    });
    let mut out = out.lock();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        match r.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if out.write_all(&buf[..n]).and_then(|()| out.flush()).is_err() {
                    return FATAL;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => {
                eprintln!("fatal: mascc: the gateway's connection: {e}");
                return FATAL;
            }
        }
    }
    0
}

pub const USAGE: &str = "usage: git-remote-mascc <remote> mascc::<socket>
       mascc remote-helper <remote> mascc::<socket>

The git remote helper for a sandbox: git runs it for a remote URL
mascc::<socket path>, and it fetches from and pushes to the shared remote
through the sandbox's gateway socket (mascc gateway, run outside the sandbox).
Install it as git-remote-mascc on PATH: a link to the mascc binary is enough.

options:
  -h, --help        show this help
";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_url_names_its_socket() {
        assert_eq!(socket_of("/run/mascc/gw.sock"), Some(PathBuf::from("/run/mascc/gw.sock")));
        assert_eq!(socket_of("unix:/run/gw.sock"), Some(PathBuf::from("/run/gw.sock")));
        assert_eq!(socket_of("mascc::/run/gw.sock"), Some(PathBuf::from("/run/gw.sock")));
        assert_eq!(socket_of(" "), None);
    }
}
