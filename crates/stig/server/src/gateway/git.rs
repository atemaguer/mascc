//! Git through the gateway (spec/grpc.md "Gateways", "Git"): the gateway's side of a git connection from a sandbox.
//!
//! The sandbox's git runs the remote helper (`git-remote-mascc`, [`super::helper`]) for a remote URL
//! `mascc::<socket>`. The helper connects to the sandbox's socket and sends one line, `mascc-git/1 <service>
//! [<GIT_PROTOCOL>]`; the gateway answers `ok` (or `error <why>`), runs `git upload-pack` (fetch) or `git
//! receive-pack` (push) on the sandbox's shared remote, and from then on the connection is that service's pipe. No
//! other service, no other repository: the request names neither a host nor a path.
//!
//! A push's commands (`<old> <new> <ref>`) are read as they pass, for the log; after the service ends, each ref is
//! looked up in the remote: `ok` when it has the new value, else `refused`.

use std::path::Path;
use std::process::Stdio;
use std::time::SystemTime;

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use super::config::Sandbox;
use super::log::{record, Log};

/// The first word of a git request's line.
pub const MAGIC: &str = "mascc-git/1";
/// The services a sandbox may ask for.
pub const SERVICES: &[&str] = &["git-upload-pack", "git-receive-pack"];
/// The longest request line.
const MAX_LINE: usize = 1024;

/// Whether a GIT_PROTOCOL value is one to pass on (git's own form: `version=2`, `key=value:key=value`).
pub fn valid_protocol(p: &str) -> bool {
    !p.is_empty() && p.len() <= 256 && p.chars().all(|c| c.is_ascii_alphanumeric() || "=:._-".contains(c))
}

/// A push's command, as the client sent it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Command {
    pub old: String,
    pub new: String,
    pub refname: String,
}

/// Reads a push's commands from the bytes the client sends to receive-pack: pkt-lines up to the first flush-pkt
/// (`0000`); what follows (the pack) is not looked at.
#[derive(Debug, Default)]
pub struct PushParser {
    buf: Vec<u8>,
    done: bool,
    pub commands: Vec<Command>,
}

impl PushParser {
    /// Feed the next bytes the client sent.
    pub fn feed(&mut self, bytes: &[u8]) {
        if self.done {
            return;
        }
        self.buf.extend_from_slice(bytes);
        loop {
            if self.buf.len() < 4 {
                return;
            }
            let Some(len) = std::str::from_utf8(&self.buf[..4]).ok().and_then(|h| usize::from_str_radix(h, 16).ok()) else {
                self.done = true;
                return;
            };
            if len == 0 {
                self.done = true;
                self.buf.clear();
                return;
            }
            if !(4..=65_520).contains(&len) {
                self.done = true;
                return;
            }
            if self.buf.len() < len {
                if self.buf.len() > 1 << 20 {
                    self.done = true;
                }
                return;
            }
            let line: Vec<u8> = self.buf.drain(..len).skip(4).collect();
            let line = String::from_utf8_lossy(&line);
            let line = line.split('\0').next().unwrap_or("").trim_end_matches('\n');
            let mut w = line.splitn(3, ' ');
            if let (Some(old), Some(new), Some(refname)) = (w.next(), w.next(), w.next()) {
                let hex = |s: &str| (s.len() == 40 || s.len() == 64) && s.chars().all(|c| c.is_ascii_hexdigit());
                if hex(old) && hex(new) {
                    self.commands.push(Command { old: old.into(), new: new.into(), refname: refname.into() });
                }
            }
        }
    }
}

/// What a ref is in `repo` now (None: it has none).
async fn ref_value(repo: &Path, refname: &str) -> Option<String> {
    let out = tokio::process::Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["rev-parse", "-q", "--verify", &format!("{refname}^{{}}")])
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .await
        .ok()?;
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (out.status.success() && !s.is_empty()).then_some(s)
}

/// Write `error <why>` to the helper and log the refusal.
async fn refuse<W: AsyncWrite + Unpin>(w: &mut W, log: &Log, sb: &Sandbox, started: SystemTime, service: Option<&str>, why: &str) {
    let _ = w.write_all(format!("error {why}\n").as_bytes()).await;
    let _ = w.shutdown().await;
    let mut r = record(sb, started, "git");
    r["service"] = json!(service);
    r["result"] = json!("error");
    r["message"] = json!(why);
    log.write(r);
}

/// Serve one git connection: `stream` is the sandbox's connection with the request line next to read.
pub async fn serve<S>(stream: S, sb: &Sandbox, log: &Log)
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let started = SystemTime::now();
    let (r, mut w) = tokio::io::split(stream);
    let mut r = tokio::io::BufReader::new(r);
    let mut line = Vec::new();
    let read = tokio::time::timeout(std::time::Duration::from_secs(10), (&mut r).take(MAX_LINE as u64).read_until(b'\n', &mut line)).await;
    let line = match read {
        Ok(Ok(_)) if line.ends_with(b"\n") => String::from_utf8_lossy(&line).trim_end().to_string(),
        _ => return refuse(&mut w, log, sb, started, None, "no request line").await,
    };
    let mut words = line.split(' ');
    let (magic, service, protocol) = (words.next(), words.next(), words.next());
    if magic != Some(MAGIC) || words.next().is_some() {
        return refuse(&mut w, log, sb, started, None, &format!("not a {MAGIC} request")).await;
    }
    let Some(service) = service.filter(|s| SERVICES.contains(s)) else {
        return refuse(&mut w, log, sb, started, service, &format!("the gateway relays {} only", SERVICES.join(" and "))).await;
    };
    if protocol.is_some_and(|p| !valid_protocol(p)) {
        return refuse(&mut w, log, sb, started, Some(service), "GIT_PROTOCOL is not one git sends").await;
    }
    let Some(remote) = sb.remote.clone() else {
        return refuse(&mut w, log, sb, started, Some(service), &format!("this gateway relays no git for the sandbox {} (no `remote` in its configuration)", sb.id)).await;
    };
    let mut cmd = tokio::process::Command::new("git");
    cmd.arg(&service[4..]).arg(&remote).env("GIT_CONFIG_NOSYSTEM", "1").env_remove("GIT_PROTOCOL").stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
    if let Some(p) = protocol {
        cmd.env("GIT_PROTOCOL", p);
    }
    // It relays for as long as the client pushes or fetches: it must not hold another connection's socket open.
    // SAFETY: cloexec_inherited only makes system calls (async-signal-safe).
    unsafe {
        cmd.pre_exec(|| {
            mascc_stig_git::child::cloexec_inherited();
            Ok(())
        });
    }
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return refuse(&mut w, log, sb, started, Some(service), &format!("git {}: {e}", &service[4..])).await,
    };
    if w.write_all(b"ok\n").await.is_err() {
        let _ = child.kill().await;
        return;
    }
    let (Some(mut stdin), Some(mut stdout), Some(mut stderr)) = (child.stdin.take(), child.stdout.take(), child.stderr.take()) else {
        let _ = child.kill().await;
        return;
    };
    let push = service == "git-receive-pack";
    // The client's bytes to the service (a push's commands read on the way), until the client closes its side.
    let parser = std::sync::Arc::new(std::sync::Mutex::new(PushParser::default()));
    let seen = parser.clone();
    let to_service = tokio::spawn(async move {
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            let n = match r.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => n,
            };
            if push {
                seen.lock().unwrap_or_else(|p| p.into_inner()).feed(&buf[..n]);
            }
            if stdin.write_all(&buf[..n]).await.is_err() {
                break;
            }
        }
    });
    let err_text = tokio::spawn(async move {
        let mut s = Vec::new();
        let _ = (&mut stderr).take(64 * 1024).read_to_end(&mut s).await;
        String::from_utf8_lossy(&s).trim().to_string()
    });
    let copied = tokio::io::copy(&mut stdout, &mut w).await;
    let _ = w.flush().await;
    let status = child.wait().await;
    let _ = w.shutdown().await;
    // The service has ended: what the client still sends goes nowhere.
    to_service.abort();
    let commands = std::mem::take(&mut parser.lock().unwrap_or_else(|p| p.into_inner()).commands);
    let err_text = err_text.await.unwrap_or_default();
    let ok = status.as_ref().is_ok_and(|s| s.success()) && copied.is_ok();
    let mut rec = record(sb, started, "git");
    rec["service"] = json!(service);
    if let Some(p) = protocol {
        rec["protocol"] = json!(p);
    }
    if push {
        let mut refs = Vec::new();
        for c in &commands {
            let now = ref_value(&remote, &c.refname).await;
            let deleting = c.new.chars().all(|ch| ch == '0');
            let landed = if deleting { now.is_none() } else { now.as_deref() == Some(c.new.as_str()) };
            refs.push(json!({ "ref": c.refname, "old": c.old, "new": c.new, "result": if landed { "ok" } else { "refused" } }));
        }
        rec["refs"] = Value::Array(refs);
    }
    rec["result"] = json!(if ok { "ok" } else { "error" });
    if !ok {
        let why = match (&status, &copied) {
            (Ok(s), Ok(_)) => format!("git {} exited with {s}", &service[4..]),
            (Err(e), _) => e.to_string(),
            (_, Err(e)) => format!("the connection: {e}"),
        };
        rec["message"] = json!(if err_text.is_empty() { why } else { format!("{why}: {err_text}") });
    }
    log.write(rec);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pkt(s: &str) -> Vec<u8> {
        format!("{:04x}{s}", s.len() + 4).into_bytes()
    }

    #[test]
    fn a_pushs_commands_are_read_up_to_the_flush_in_any_pieces() {
        let a = "1".repeat(40);
        let b = "2".repeat(40);
        let z = "0".repeat(40);
        let mut bytes = pkt(&format!("{a} {b} refs/heads/x\0report-status side-band-64k\n"));
        bytes.extend(pkt(&format!("{z} {b} refs/mascc/wip/w\n")));
        bytes.extend(b"0000PACK\x00\x00\x00\x02garbage 0000 more".iter());
        for size in [1, 3, 7, bytes.len()] {
            let mut p = PushParser::default();
            for chunk in bytes.chunks(size) {
                p.feed(chunk);
            }
            assert_eq!(
                p.commands,
                vec![Command { old: a.clone(), new: b.clone(), refname: "refs/heads/x".into() }, Command { old: z.clone(), new: b.clone(), refname: "refs/mascc/wip/w".into() }],
                "chunks of {size}"
            );
        }
        let mut p = PushParser::default();
        p.feed(b"zzzz");
        p.feed(&pkt(&format!("{a} {b} refs/heads/x\n")));
        assert!(p.commands.is_empty(), "not pkt-lines: nothing read");
    }

    #[test]
    fn only_git_protocol_values_git_sends_pass() {
        assert!(valid_protocol("version=2"));
        assert!(valid_protocol("version=2:object-format=sha256"));
        assert!(!valid_protocol(""));
        assert!(!valid_protocol("version=2;rm -rf"));
        assert!(!valid_protocol("a b"));
    }
}
