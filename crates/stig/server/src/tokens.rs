//! The bearer tokens of the TCP listener (spec/grpc.md "Authentication"): a file mapping each token to the user it
//! stands for, `{"<token>": "<user>", …}`, by default `<state dir>/tokens.json`. A token may instead map to
//! `{"user": "<name>", "role": "gateway"}`: the token of a gateway (`mascc gateway`), whose calls name the sandbox
//! they come from (spec/grpc.md "Gateways"). It must be private (no access for the group or others). The server reads
//! it again when it changes, so a token can be added or revoked while it runs.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// The default tokens file of a state directory.
pub fn default_path(data_dir: &Path) -> PathBuf {
    data_dir.join("tokens.json")
}

/// What a token stands for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// The user (for a gateway token: the gateway's name, used only in logs; its calls act as the sandbox's user).
    pub user: String,
    /// Whether it is a gateway's token (`"role": "gateway"`).
    pub gateway: bool,
}

/// The role of a gateway's token in the tokens file.
pub const GATEWAY_ROLE: &str = "gateway";

/// The tokens a server accepts, as last read from their file.
#[derive(Debug)]
pub struct Tokens {
    path: PathBuf,
    stamp: Option<(SystemTime, u64)>,
    map: HashMap<String, Entry>,
}

/// One entry of the file: `"<user>"`, or `{"user": "<user>", "role": "user" | "gateway"}`.
fn entry(path: &Path, v: &serde_json::Value) -> Result<Entry, String> {
    let name = |v: Option<&serde_json::Value>| v.and_then(serde_json::Value::as_str).map(str::trim).filter(|u| !u.is_empty()).map(str::to_string);
    if let Some(user) = name(Some(v)) {
        return Ok(Entry { user, gateway: false });
    }
    let o = v.as_object().ok_or_else(|| format!("{}: a token maps to its user (a string) or to {{\"user\": …, \"role\": …}}", path.display()))?;
    let user = name(o.get("user")).ok_or_else(|| format!("{}: the user of a token is a non-empty string", path.display()))?;
    let gateway = match o.get("role").map(|r| r.as_str()) {
        None | Some(Some("user")) => false,
        Some(Some(GATEWAY_ROLE)) => true,
        Some(other) => return Err(format!("{}: a token's role is \"user\" or \"gateway\", not {}", path.display(), other.map(str::to_string).unwrap_or_else(|| "a non-string".into()))),
    };
    if let Some(k) = o.keys().find(|k| !["user", "role"].contains(&k.as_str())) {
        return Err(format!("{}: a token's entry has `user` and `role` only, not `{k}`", path.display()));
    }
    Ok(Entry { user, gateway })
}

/// Read a tokens file: the map, or what is wrong with it.
fn read(path: &Path) -> Result<HashMap<String, Entry>, String> {
    use std::os::unix::fs::PermissionsExt;
    let meta = std::fs::metadata(path).map_err(|e| format!("{}: {e}", path.display()))?;
    if meta.permissions().mode() & 0o077 != 0 {
        return Err(format!("{}: a tokens file must be private to its owner (chmod 600)", path.display()));
    }
    let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let v: serde_json::Value = serde_json::from_str(&text).map_err(|e| format!("{}: not JSON: {e}", path.display()))?;
    let obj = v.as_object().ok_or_else(|| format!("{}: expected an object mapping each token to its user", path.display()))?;
    let mut map = HashMap::new();
    for (token, v) in obj {
        let e = entry(path, v)?;
        if token.len() < 16 {
            return Err(format!("{}: a token has at least 16 characters", path.display()));
        }
        map.insert(token.clone(), e);
    }
    Ok(map)
}

fn stamp(path: &Path) -> Option<(SystemTime, u64)> {
    let m = std::fs::metadata(path).ok()?;
    Some((m.modified().ok()?, m.len()))
}

impl Tokens {
    /// Load the tokens file (it must exist, be private, and be valid).
    pub fn load(path: &Path) -> Result<Tokens, String> {
        let stamp = stamp(path);
        let map = read(path)?;
        Ok(Tokens { path: path.to_path_buf(), stamp, map })
    }

    /// Read the file again if it changed. A file that became invalid is logged and the tokens are kept as they were;
    /// a file that was removed revokes every token.
    pub fn refresh(&mut self) -> Option<String> {
        let now = stamp(&self.path);
        if now == self.stamp {
            return None;
        }
        self.stamp = now;
        if now.is_none() {
            self.map.clear();
            return Some(format!("{}: removed: no token is accepted", self.path.display()));
        }
        match read(&self.path) {
            Ok(m) => {
                self.map = m;
                None
            }
            Err(e) => Some(format!("{e} (the tokens read before are kept)")),
        }
    }

    /// What a token stands for. Every token is compared, whatever matches, in time that does not depend on where
    /// they differ.
    pub fn entry_of(&self, token: &str) -> Option<Entry> {
        let mut found = None;
        for (t, e) in &self.map {
            if constant_time_eq(t.as_bytes(), token.as_bytes()) {
                found = Some(e.clone());
            }
        }
        found
    }

    /// The user of a token.
    pub fn user_of(&self, token: &str) -> Option<String> {
        self.entry_of(token).map(|e| e.user)
    }

    pub fn len(&self) -> usize {
        self.map.len()
    }

    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// A new random token (32 bytes from the system's random source, as hex).
pub fn new_token() -> Result<String, String> {
    use std::io::Read;
    let mut b = [0u8; 32];
    std::fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut b)).map_err(|e| format!("/dev/urandom: {e}"))?;
    Ok(b.iter().map(|x| format!("{x:02x}")).collect())
}

/// Add a new token for `user` to the tokens file (created private if it does not exist): the token. `gateway`: a
/// gateway's token (`{"user": …, "role": "gateway"}`).
pub fn add(path: &Path, user: &str, gateway: bool) -> Result<String, String> {
    use std::os::unix::fs::OpenOptionsExt;
    let user = user.trim();
    if user.is_empty() {
        return Err("a token's user is a non-empty name".into());
    }
    let mut map: serde_json::Map<String, serde_json::Value> = if path.exists() {
        read(path)?;
        let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
        serde_json::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?
    } else {
        serde_json::Map::new()
    };
    let token = new_token()?;
    let v = if gateway { serde_json::json!({ "user": user, "role": GATEWAY_ROLE }) } else { serde_json::Value::String(user.to_string()) };
    map.insert(token.clone(), v);
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d).map_err(|e| format!("{}: {e}", d.display()))?;
    }
    let tmp = path.with_extension(format!("{}.tmp", std::process::id()));
    let mut f = std::fs::OpenOptions::new().create(true).truncate(true).write(true).mode(0o600).open(&tmp).map_err(|e| format!("{}: {e}", tmp.display()))?;
    let text = serde_json::to_string_pretty(&serde_json::Value::Object(map)).map_err(|e| e.to_string())?;
    std::io::Write::write_all(&mut f, format!("{text}\n").as_bytes()).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, path).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(token)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_are_read_checked_reloaded_and_added() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("tokens.json");
        let t1 = add(&p, "alice", false).unwrap();
        assert_eq!(std::fs::metadata(&p).unwrap().permissions().mode() & 0o777, 0o600);
        let mut tokens = Tokens::load(&p).unwrap();
        assert_eq!(tokens.user_of(&t1).as_deref(), Some("alice"));
        assert_eq!(tokens.user_of("not-a-token-at-all"), None);
        assert_eq!(tokens.user_of(""), None);
        std::thread::sleep(std::time::Duration::from_millis(20));
        let t2 = add(&p, "bob", false).unwrap();
        assert_eq!(tokens.refresh(), None);
        assert_eq!(tokens.user_of(&t2).as_deref(), Some("bob"));
        assert_eq!(tokens.len(), 2);
        std::thread::sleep(std::time::Duration::from_millis(20));
        let g = add(&p, "gw", true).unwrap();
        assert_eq!(tokens.refresh(), None);
        assert_eq!(tokens.entry_of(&g), Some(Entry { user: "gw".into(), gateway: true }));
        assert_eq!(tokens.entry_of(&t1), Some(Entry { user: "alice".into(), gateway: false }));
        let text = std::fs::read_to_string(&p).unwrap();
        assert!(text.contains("\"role\": \"gateway\""), "{text}");
        assert!(text.contains(&format!("\"{t1}\": \"alice\"")), "the other entries are kept as they were: {text}");
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(Tokens::load(&p).unwrap_err().contains("private"));
        std::fs::write(&p, "{\"short\": \"x\"}").unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(Tokens::load(&p).unwrap_err().contains("16 characters"));
        std::fs::write(&p, "{\"0123456789abcdef0\": {\"user\": \"x\", \"role\": \"admin\"}}").unwrap();
        assert!(Tokens::load(&p).unwrap_err().contains("role"));
        std::fs::write(&p, "{\"0123456789abcdef0\": {\"user\": \"x\", \"agent\": \"y\"}}").unwrap();
        assert!(Tokens::load(&p).unwrap_err().contains("`agent`"));
        std::fs::remove_file(&p).unwrap();
        assert!(tokens.refresh().unwrap().contains("removed"));
        assert_eq!(tokens.user_of(&t1), None);
    }
}
