//! The gateway's configuration file (spec/grpc.md "Gateways"; docs/sandboxes.md): JSON, written by the operator.
//!
//! ```json
//! {
//!   "coordinator": "coord.example:7443",
//!   "ca": "coordinator-ca.pem",
//!   "token_file": "gateway.token",
//!   "log": "gateway.log",
//!   "sandboxes": [
//!     { "id": "sb-1", "user": "alice", "agent": "agent-1", "socket": "/run/mascc/sb-1.sock", "remote": "/srv/git/app.git" }
//!   ]
//! }
//! ```
//!
//! `coordinator`, `ca` and `token_file` may be given per sandbox instead (a sandbox's own wins). Relative paths are
//! taken from the file's directory.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use serde_json::Value;

/// One sandbox the gateway serves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sandbox {
    /// The sandbox's id: the machine of its workspaces at the coordinator.
    pub id: String,
    pub user: String,
    pub agent: String,
    /// The Unix socket the gateway listens on for it (the operator mounts it into the sandbox).
    pub socket: PathBuf,
    /// The coordinator's address, `<host>:<port>` (TLS).
    pub coordinator: String,
    /// The CA file the coordinator's certificate is checked against (None: the usual web roots).
    pub ca: Option<PathBuf>,
    /// The file holding the gateway's token (`role: gateway` in the coordinator's tokens file).
    pub token_file: PathBuf,
    /// The shared remote, a repository on the gateway's machine, whose git service the gateway relays for this
    /// sandbox (None: no git for it).
    pub remote: Option<PathBuf>,
    /// The socket file's mode (default 0600).
    pub socket_mode: u32,
}

/// The whole file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    /// The log of every relayed request (JSON lines).
    pub log: PathBuf,
    pub sandboxes: Vec<Sandbox>,
}

/// A name the gateway puts in a request's metadata: letters, digits and `. _ - @ +`, at most 128 characters.
pub fn valid_name(s: &str) -> bool {
    !s.is_empty() && s.len() <= 128 && s.chars().all(|c| c.is_ascii_alphanumeric() || "._-@+".contains(c))
}

fn path_of(base: &Path, s: &str) -> PathBuf {
    let p = Path::new(s);
    mascc_stig_core::home::resolve(&if p.is_absolute() { p.to_path_buf() } else { base.join(p) })
}

/// Read and check a configuration file.
pub fn load(path: &Path) -> Result<Config, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let base = path.parent().map(Path::to_path_buf).unwrap_or_default();
    let base = if base.as_os_str().is_empty() { std::env::current_dir().unwrap_or_default() } else { base };
    parse(&text, &base).map_err(|e| format!("{}: {e}", path.display()))
}

/// Parse a configuration (relative paths from `base`).
pub fn parse(text: &str, base: &Path) -> Result<Config, String> {
    let v: Value = serde_json::from_str(text).map_err(|e| format!("not JSON: {e}"))?;
    let top = v.as_object().ok_or("expected an object")?;
    const TOP: &[&str] = &["coordinator", "ca", "token_file", "log", "sandboxes"];
    const SB: &[&str] = &["id", "user", "agent", "socket", "coordinator", "ca", "token_file", "remote", "socket_mode"];
    if let Some(k) = top.keys().find(|k| !TOP.contains(&k.as_str())) {
        return Err(format!("unknown key `{k}` (known: {})", TOP.join(", ")));
    }
    let s = |o: &serde_json::Map<String, Value>, k: &str| -> Result<Option<String>, String> {
        match o.get(k) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(x)) if !x.trim().is_empty() => Ok(Some(x.trim().to_string())),
            Some(_) => Err(format!("`{k}` is a non-empty string")),
        }
    };
    let log = s(top, "log")?.ok_or("`log` names the file every relayed request is written to")?;
    let list = top.get("sandboxes").and_then(Value::as_array).ok_or("`sandboxes` is a list of the sandboxes to serve")?;
    if list.is_empty() {
        return Err("`sandboxes` is empty: nothing to serve".into());
    }
    let mut out = Vec::new();
    let (mut ids, mut sockets) = (HashSet::new(), HashSet::new());
    for (i, sb) in list.iter().enumerate() {
        let o = sb.as_object().ok_or_else(|| format!("sandboxes[{i}] is an object"))?;
        if let Some(k) = o.keys().find(|k| !SB.contains(&k.as_str())) {
            return Err(format!("sandboxes[{i}]: unknown key `{k}` (known: {})", SB.join(", ")));
        }
        let at = |k: &str| format!("sandboxes[{i}].{k}");
        let name = |k: &str| -> Result<String, String> {
            let v = s(o, k)?.ok_or_else(|| format!("{} is required", at(k)))?;
            if !valid_name(&v) {
                return Err(format!("{} = {v:?}: a name is letters, digits and . _ - @ + (at most 128)", at(k)));
            }
            Ok(v)
        };
        let id = name("id")?;
        let user = name("user")?;
        let agent = name("agent")?;
        let socket = path_of(base, &s(o, "socket")?.ok_or_else(|| format!("{} is required", at("socket")))?);
        let coordinator = s(o, "coordinator")?.or(s(top, "coordinator")?).ok_or_else(|| format!("{}: no coordinator (`coordinator` here or at the top)", at("coordinator")))?;
        match mascc_proto::Address::parse(&coordinator) {
            Ok(a) if a.is_tcp() => {}
            Ok(_) => return Err(format!("{}: {coordinator} is not <host>:<port> (the coordinator is reached over TCP with TLS)", at("coordinator"))),
            Err(e) => return Err(format!("{}: {e}", at("coordinator"))),
        }
        let ca = s(o, "ca")?.or(s(top, "ca")?).map(|c| path_of(base, &c));
        let token_file = s(o, "token_file")?.or(s(top, "token_file")?).map(|c| path_of(base, &c)).ok_or_else(|| format!("{}: no token file (`token_file` here or at the top)", at("token_file")))?;
        let remote = s(o, "remote")?.map(|r| path_of(base, r.strip_prefix("file://").unwrap_or(&r)));
        let socket_mode = match o.get("socket_mode") {
            None | Some(Value::Null) => 0o600,
            Some(Value::String(m)) => u32::from_str_radix(m.trim_start_matches("0o"), 8).ok().filter(|m| *m <= 0o777).ok_or_else(|| format!("{}: an octal mode like \"0660\"", at("socket_mode")))?,
            Some(_) => return Err(format!("{}: an octal mode as a string, like \"0660\"", at("socket_mode"))),
        };
        if !ids.insert(id.clone()) {
            return Err(format!("{}: the sandbox {id} is named twice", at("id")));
        }
        if !sockets.insert(socket.clone()) {
            return Err(format!("{}: the socket {} is given twice", at("socket"), socket.display()));
        }
        out.push(Sandbox { id, user, agent, socket, coordinator, ca, token_file, remote, socket_mode });
    }
    Ok(Config { log: path_of(base, &log), sandboxes: out })
}

/// The gateway's token, from its file (which must be private to its owner).
pub fn read_token(path: &Path) -> Result<String, String> {
    use std::os::unix::fs::PermissionsExt;
    let meta = std::fs::metadata(path).map_err(|e| format!("the token file {}: {e}", path.display()))?;
    if meta.permissions().mode() & 0o077 != 0 {
        return Err(format!("the token file {} must be private to its owner (chmod 600)", path.display()));
    }
    let t = std::fs::read_to_string(path).map_err(|e| format!("the token file {}: {e}", path.display()))?.trim().to_string();
    if t.len() < 16 || !t.chars().all(|c| c.is_ascii_graphic()) {
        return Err(format!("the token file {} holds no token (at least 16 printable characters)", path.display()));
    }
    Ok(t)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_config_is_read_with_defaults_from_the_top_and_checked() {
        let base = Path::new("/etc/gw");
        let c = parse(
            r#"{"coordinator": "coord:7443", "ca": "ca.pem", "token_file": "gw.token", "log": "/var/log/gw.log",
                "sandboxes": [
                  {"id": "sb-1", "user": "alice", "agent": "a1", "socket": "s1.sock", "remote": "file:///srv/app.git"},
                  {"id": "sb-2", "user": "bob", "agent": "a2", "socket": "/run/s2.sock", "coordinator": "other:1", "socket_mode": "0660"}
                ]}"#,
            base,
        )
        .unwrap();
        assert_eq!(c.log, PathBuf::from("/var/log/gw.log"));
        let (a, b) = (&c.sandboxes[0], &c.sandboxes[1]);
        assert_eq!((a.socket.as_path(), a.coordinator.as_str(), a.ca.as_deref(), a.token_file.as_path()), (Path::new("/etc/gw/s1.sock"), "coord:7443", Some(Path::new("/etc/gw/ca.pem")), Path::new("/etc/gw/gw.token")));
        assert_eq!(a.remote.as_deref(), Some(Path::new("/srv/app.git")));
        assert_eq!(a.socket_mode, 0o600);
        assert_eq!((b.coordinator.as_str(), b.remote.as_deref(), b.socket_mode), ("other:1", None, 0o660));

        let bad = |text: &str, want: &str| {
            let e = parse(text, base).unwrap_err();
            assert!(e.contains(want), "{text}: {e}");
        };
        let sb = |extra: &str| format!(r#"{{"coordinator": "c:1", "token_file": "t", "log": "l", "sandboxes": [{{"id": "s", "user": "u", "agent": "a", "socket": "x"{extra}}}]}}"#);
        bad(&sb(r#", "user": "al ice""#), "a name is");
        bad(&sb(r#", "colour": "red""#), "unknown key `colour`");
        bad(&sb(r#", "coordinator": "unix:/x""#), "not <host>:<port>");
        bad(r#"{"token_file": "t", "log": "l", "sandboxes": [{"id": "s", "user": "u", "agent": "a", "socket": "x"}]}"#, "no coordinator");
        bad(r#"{"coordinator": "c:1", "token_file": "t", "sandboxes": []}"#, "`log`");
        bad(r#"{"coordinator": "c:1", "token_file": "t", "log": "l", "sandboxes": []}"#, "empty");
        bad(
            r#"{"coordinator": "c:1", "token_file": "t", "log": "l", "sandboxes": [{"id": "s", "user": "u", "agent": "a", "socket": "x"}, {"id": "s", "user": "u", "agent": "a", "socket": "y"}]}"#,
            "named twice",
        );
        bad(
            r#"{"coordinator": "c:1", "token_file": "t", "log": "l", "sandboxes": [{"id": "s", "user": "u", "agent": "a", "socket": "x"}, {"id": "t", "user": "u", "agent": "a", "socket": "x"}]}"#,
            "given twice",
        );
    }
}
