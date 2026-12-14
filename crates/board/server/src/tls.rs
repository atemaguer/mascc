//! TCP with TLS (spec/board.md §9.2): the server's certificate and key, by default `<state dir>/tls/cert.pem` and
//! `key.pem`, and the self-signed pair `mascc board serve --tls-init` makes there. The same approach as `mascc serve`
//! (spec/grpc.md "Transport"), written again here: the board depends on no awareness crate.

use std::path::{Path, PathBuf};

pub fn default_paths(dir: &Path) -> (PathBuf, PathBuf) {
    let d = dir.join("tls");
    (d.join("cert.pem"), d.join("key.pem"))
}

/// The names a self-signed certificate is made for: `localhost`, `127.0.0.1`, `::1`, this machine's host name, and
/// the names given.
pub fn default_names(extra: &[String]) -> Vec<String> {
    let mut names: Vec<String> = vec!["localhost".into(), "127.0.0.1".into(), "::1".into()];
    let mut buf = [0u8; 256];
    // SAFETY: gethostname writes at most `len` bytes into the buffer we own.
    if unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) } == 0 {
        let end = buf.iter().position(|b| *b == 0).unwrap_or(buf.len());
        let h = String::from_utf8_lossy(&buf[..end]).trim().to_string();
        if !h.is_empty() {
            names.push(h);
        }
    }
    names.extend(extra.iter().map(|n| n.trim().to_string()).filter(|n| !n.is_empty()));
    let mut seen = std::collections::HashSet::new();
    names.retain(|n| seen.insert(n.clone()));
    names
}

/// Make a self-signed certificate and key in `<state dir>/tls` (0700; the key 0600) unless the pair is there. The
/// certificate is what clients trust (`MASCC_CA`). Returns the paths and whether they were made now.
pub fn init(dir: &Path, names: &[String]) -> Result<(PathBuf, PathBuf, bool), String> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let (cert, key) = default_paths(dir);
    if cert.exists() && key.exists() {
        return Ok((cert, key, false));
    }
    let tls = dir.join("tls");
    std::fs::create_dir_all(&tls).map_err(|e| format!("{}: {e}", tls.display()))?;
    std::fs::set_permissions(&tls, std::fs::Permissions::from_mode(0o700)).map_err(|e| e.to_string())?;
    let made = rcgen::generate_simple_self_signed(names.to_vec()).map_err(|e| format!("making a certificate: {e}"))?;
    let write = |p: &Path, text: &str, mode: u32| -> Result<(), String> {
        let tmp = p.with_extension(format!("tmp{}", std::process::id()));
        let mut f = std::fs::OpenOptions::new().create(true).truncate(true).write(true).mode(mode).open(&tmp).map_err(|e| format!("{}: {e}", tmp.display()))?;
        std::io::Write::write_all(&mut f, text.as_bytes()).map_err(|e| e.to_string())?;
        std::fs::rename(&tmp, p).map_err(|e| format!("{}: {e}", p.display()))
    };
    write(&key, &made.key_pair.serialize_pem(), 0o600)?;
    write(&cert, &made.cert.pem(), 0o644)?;
    Ok((cert, key, true))
}
