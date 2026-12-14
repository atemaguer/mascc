//! TCP with TLS (spec/grpc.md "Transport"): the server's certificate and key, and the self-signed pair
//! `mascc serve --tls-init` makes in the state directory. rustls with ring: no OpenSSL.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use tokio_rustls::rustls;

/// The directory of the server's certificate and key in a state directory: `<state dir>/tls`.
pub fn tls_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("tls")
}

/// The default certificate and key: `<state dir>/tls/cert.pem` and `<state dir>/tls/key.pem`.
pub fn default_paths(data_dir: &Path) -> (PathBuf, PathBuf) {
    let d = tls_dir(data_dir);
    (d.join("cert.pem"), d.join("key.pem"))
}

/// The names a self-signed certificate is made for: `localhost`, `127.0.0.1`, `::1`, this machine's host name, and
/// the names given.
pub fn default_names(extra: &[String]) -> Vec<String> {
    let mut names: Vec<String> = vec!["localhost".into(), "127.0.0.1".into(), "::1".into()];
    if let Some(h) = host_name() {
        names.push(h);
    }
    for n in extra {
        if !n.trim().is_empty() {
            names.push(n.trim().to_string());
        }
    }
    let mut seen = std::collections::HashSet::new();
    names.retain(|n| seen.insert(n.clone()));
    names
}

fn host_name() -> Option<String> {
    let mut buf = [0u8; 256];
    // SAFETY: gethostname writes at most `len` bytes into the buffer we own.
    let r = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) };
    if r != 0 {
        return None;
    }
    let end = buf.iter().position(|b| *b == 0).unwrap_or(buf.len());
    let s = String::from_utf8_lossy(&buf[..end]).trim().to_string();
    (!s.is_empty()).then_some(s)
}

/// What [`init`] did.
#[derive(Debug, Clone)]
pub struct Initialized {
    pub cert: PathBuf,
    pub key: PathBuf,
    /// false: the pair was there already, and was kept.
    pub created: bool,
    pub names: Vec<String>,
}

/// Make a self-signed certificate and its key in `<state dir>/tls` (the directory 0700, the key 0600), for `names`,
/// unless the pair is there already. The certificate is also what clients trust (`MASCC_CA`): copy `cert.pem` to them.
pub fn init(data_dir: &Path, names: &[String]) -> Result<Initialized, String> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let (cert, key) = default_paths(data_dir);
    if cert.exists() && key.exists() {
        return Ok(Initialized { cert, key, created: false, names: vec![] });
    }
    let dir = tls_dir(data_dir);
    std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).map_err(|e| e.to_string())?;
    let made = rcgen::generate_simple_self_signed(names.to_vec()).map_err(|e| format!("making a certificate: {e}"))?;
    let write = |p: &Path, text: &str, mode: u32| -> Result<(), String> {
        let tmp = p.with_extension(format!("{}.tmp", std::process::id()));
        let mut f = std::fs::OpenOptions::new().create(true).truncate(true).write(true).mode(mode).open(&tmp).map_err(|e| format!("{}: {e}", tmp.display()))?;
        std::io::Write::write_all(&mut f, text.as_bytes()).map_err(|e| e.to_string())?;
        std::fs::rename(&tmp, p).map_err(|e| format!("{}: {e}", p.display()))
    };
    write(&key, &made.key_pair.serialize_pem(), 0o600)?;
    write(&cert, &made.cert.pem(), 0o644)?;
    Ok(Initialized { cert, key, created: true, names: names.to_vec() })
}

/// The TLS acceptor of a certificate (PEM: the server's certificate first, then its chain) and its key (PEM).
pub fn acceptor(cert: &Path, key: &Path) -> Result<tokio_rustls::TlsAcceptor, String> {
    use rustls::pki_types::pem::PemObject;
    use rustls::pki_types::{CertificateDer, PrivateKeyDer};
    let chain: Vec<CertificateDer<'static>> = CertificateDer::pem_file_iter(cert)
        .map_err(|e| format!("{}: {e}", cert.display()))?
        .collect::<Result<_, _>>()
        .map_err(|e| format!("{}: {e}", cert.display()))?;
    if chain.is_empty() {
        return Err(format!("{}: no certificate in it", cert.display()));
    }
    let key = PrivateKeyDer::from_pem_file(key).map_err(|e| format!("{}: {e}", key.display()))?;
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut config = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| e.to_string())?
        .with_no_client_auth()
        .with_single_cert(chain, key)
        .map_err(|e| format!("the certificate and its key: {e}"))?;
    // gRPC is HTTP/2.
    config.alpn_protocols = vec![b"h2".to_vec()];
    Ok(tokio_rustls::TlsAcceptor::from(Arc::new(config)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn init_makes_a_pair_once_and_the_acceptor_reads_it() {
        let d = tempfile::tempdir().unwrap();
        let names = default_names(&["mascc.example".into()]);
        assert!(names.contains(&"localhost".to_string()) && names.contains(&"mascc.example".to_string()));
        let made = init(d.path(), &names).unwrap();
        assert!(made.created);
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(&made.key).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(std::fs::metadata(tls_dir(d.path())).unwrap().permissions().mode() & 0o777, 0o700);
        let again = init(d.path(), &names).unwrap();
        assert!(!again.created, "an existing pair is kept");
        assert!(acceptor(&made.cert, &made.key).is_ok());
        assert!(acceptor(&made.key, &made.key).is_err(), "a key is not a certificate");
    }
}
