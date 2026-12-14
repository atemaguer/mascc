//! The project's keys and tokens for TCP (spec/board.md §9.2), on mascc-identity: the project's signing key, held
//! server-side in `<state dir>/signing-key.json` (mode 0600), and the public keys the server accepts tokens of, in
//! `<state dir>/keys.json` (the signing key's own, and any a host system was given). A call over TCP carries
//! `authorization: Bearer <token>`; the server checks it against the keys (signature, tenant, lifetime) and the caller
//! is the token's principal and profile, narrowed by its capabilities. The keys file is read again when it changes,
//! so a key can be added or revoked while the server runs.

use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use base64::Engine;
use mascc_identity::{KeyId, KeyRecord, KeyScope, Keyring, SigningKey, Project, Verified};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

pub fn signing_key_path(dir: &Path) -> PathBuf {
    dir.join("signing-key.json")
}

pub fn keys_path(dir: &Path) -> PathBuf {
    dir.join("keys.json")
}

#[derive(Serialize, Deserialize)]
struct StoredKey {
    id: KeyId,
    tenant: Project,
    scope: KeyScope,
    /// The Ed25519 seed, base64url.
    seed: String,
}

fn write_private(p: &Path, bytes: &[u8], mode: u32) -> Result<(), String> {
    use std::os::unix::fs::OpenOptionsExt;
    let tmp = p.with_extension(format!("tmp{}", std::process::id()));
    let mut f = std::fs::OpenOptions::new().create(true).truncate(true).write(true).mode(mode).open(&tmp).map_err(|e| format!("{}: {e}", tmp.display()))?;
    std::io::Write::write_all(&mut f, bytes).map_err(|e| format!("{}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, p).map_err(|e| format!("{}: {e}", p.display()))
}

fn private(p: &Path) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    let m = std::fs::metadata(p).map_err(|e| format!("{}: {e}", p.display()))?;
    if m.permissions().mode() & 0o077 != 0 {
        return Err(format!("{}: must be private to its owner (chmod 600)", p.display()));
    }
    Ok(())
}

/// The project's signing key: made (with every capability, for any principal) if there is none yet, and its public
/// part added to the keys file. Returns the key and whether it was made now.
pub fn init(dir: &Path, tenant: &Project) -> Result<(SigningKey, bool), String> {
    if let Ok(k) = load_signing(dir) {
        return Ok((k, false));
    }
    let k = SigningKey::generate(tenant.clone(), KeyScope::all()).map_err(|e| e.to_string())?;
    let stored = StoredKey { id: k.id().clone(), tenant: tenant.clone(), scope: k.scope().clone(), seed: B64.encode(k.seed()) };
    write_private(&signing_key_path(dir), &serde_json::to_vec_pretty(&stored).map_err(|e| e.to_string())?, 0o600)?;
    let mut records = read_records(&keys_path(dir)).unwrap_or_default();
    records.retain(|r| r.id != *k.id());
    records.push(k.record());
    write_private(&keys_path(dir), &serde_json::to_vec_pretty(&records).map_err(|e| e.to_string())?, 0o600)?;
    Ok((k, true))
}

/// The project's signing key, as `init` stored it.
pub fn load_signing(dir: &Path) -> Result<SigningKey, String> {
    let p = signing_key_path(dir);
    private(&p)?;
    let s: StoredKey = serde_json::from_slice(&std::fs::read(&p).map_err(|e| format!("{}: {e}", p.display()))?).map_err(|e| format!("{}: {e}", p.display()))?;
    let seed: [u8; 32] = B64.decode(&s.seed).ok().and_then(|v| v.try_into().ok()).ok_or_else(|| format!("{}: the seed is not 32 bytes of base64url", p.display()))?;
    SigningKey::from_seed(s.id, s.tenant, s.scope, seed).map_err(|e| e.to_string())
}

fn read_records(p: &Path) -> Result<Vec<KeyRecord>, String> {
    private(p)?;
    serde_json::from_slice(&std::fs::read(p).map_err(|e| format!("{}: {e}", p.display()))?).map_err(|e| format!("{}: a list of public keys: {e}", p.display()))
}

/// The keys a server accepts tokens of, as last read from their file.
pub struct Keys {
    path: PathBuf,
    stamp: Option<SystemTime>,
    ring: Keyring,
}

impl Keys {
    pub fn load(path: &Path) -> Result<Keys, String> {
        let mut k = Keys { path: path.to_path_buf(), stamp: None, ring: Keyring::new() };
        k.reload()?;
        Ok(k)
    }

    fn reload(&mut self) -> Result<(), String> {
        let stamp = std::fs::metadata(&self.path).and_then(|m| m.modified()).ok();
        if stamp.is_some() && stamp == self.stamp {
            return Ok(());
        }
        let mut ring = Keyring::new();
        for r in read_records(&self.path)? {
            ring.add(r);
        }
        self.ring = ring;
        self.stamp = stamp;
        Ok(())
    }

    /// Verify a token by this machine's clock, with the keys file as it is now (a file that became unreadable keeps
    /// the keys last read).
    pub fn verify(&mut self, token: &str) -> Result<Verified, mascc_identity::TokenError> {
        let _ = self.reload();
        self.ring.verify(token)
    }
}
