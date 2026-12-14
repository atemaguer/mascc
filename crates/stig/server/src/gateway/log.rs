//! The gateway's log: one JSON line per relayed request, the monitored channel (spec/grpc.md "Gateways", "The log").
//! Every line has `ts` (when the request came, ISO 8601 UTC), `ms` (how long it took), `sandbox`, `user`, `agent`,
//! `kind` (`grpc`, `git` or `refused`) and `result` (`ok`, `error`, or `cancelled`: the sandbox ended the call before
//! its answer ended, as a client that stops a watch does); a gRPC request has `method` and `status` (the
//! gRPC status code; with `message` when not 0); a git request has `service` and, for a push, `refs` (each `ref`,
//! `old`, `new` and `result`: `ok` when the remote has the new value afterwards, else `refused`).

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde_json::{json, Value};

use super::config::Sandbox;

/// The log file, appended to by every connection.
#[derive(Debug)]
pub struct Log {
    path: PathBuf,
    file: Mutex<std::fs::File>,
}

impl Log {
    /// Open (or make, private to its owner) the log file for appending.
    pub fn open(path: &Path) -> Result<Log, String> {
        use std::os::unix::fs::OpenOptionsExt;
        if let Some(d) = path.parent() {
            std::fs::create_dir_all(d).map_err(|e| format!("{}: {e}", d.display()))?;
        }
        let file = std::fs::OpenOptions::new().create(true).append(true).mode(0o600).open(path).map_err(|e| format!("the log {}: {e}", path.display()))?;
        Ok(Log { path: path.to_path_buf(), file: Mutex::new(file) })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Write one record (a JSON object) as one line, at once. A write that fails is reported on stderr.
    pub fn write(&self, record: Value) {
        let line = format!("{record}\n");
        let mut f = self.file.lock().unwrap_or_else(|p| p.into_inner());
        if let Err(e) = f.write_all(line.as_bytes()).and_then(|()| f.flush()) {
            eprintln!("mascc gateway: the log {}: {e}", self.path.display());
        }
    }
}

/// The common fields of a record: when the request came, how long it took, and who it was for.
pub fn record(sb: &Sandbox, started: std::time::SystemTime, kind: &str) -> Value {
    let ms_since_epoch = started.duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0);
    let ms = started.elapsed().map(|d| d.as_millis() as i64).unwrap_or(0);
    json!({
        "ts": mascc_stig_core::clock::iso(ms_since_epoch),
        "ms": ms,
        "sandbox": sb.id,
        "user": sb.user,
        "agent": sb.agent,
        "kind": kind,
    })
}
