//! TLS for the Postgres backend: libpq's `sslmode` and `sslrootcert` connection parameters, read by mascc (the
//! client underneath knows only `disable`, `prefer` and `require`, and verifies nothing itself).
//!
//! | `sslmode`     | encrypted                  | server certificate checked                         |
//! |---------------|----------------------------|----------------------------------------------------|
//! | `disable`     | no                         | -                                                  |
//! | `prefer`      | if the server offers TLS   | no                                                 |
//! | `require`     | yes                        | no (chain only, like `verify-ca`, if `sslrootcert` is given) |
//! | `verify-ca`   | yes                        | chain to a trusted root; any host name              |
//! | `verify-full` | yes                        | chain to a trusted root, and names the host         |
//!
//! Without `sslmode`: `verify-full`, except when every host is this machine (a Unix socket, `localhost` or a loopback
//! address), where it is `prefer` (no network between to protect, and a local server needs no certificate).
//!
//! The trusted roots: the Mozilla roots built into mascc (`webpki-roots`) by default; `sslrootcert=<file>` trusts the
//! PEM certificates in that file instead (a provider's own CA, a self-signed server); `sslrootcert=system` trusts the
//! operating system's store.

use crate::{Error, Result};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::client::WebPkiServerVerifier;
use rustls::crypto::WebPkiSupportedAlgorithms;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{CertificateError, DigitallySignedStruct, RootCertStore, SignatureScheme};
use std::path::PathBuf;
use std::sync::Arc;

/// libpq's `sslmode` (see the module's table).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SslMode {
    Disable,
    Prefer,
    Require,
    VerifyCa,
    VerifyFull,
}

impl SslMode {
    pub fn parse(s: &str) -> Result<SslMode> {
        Ok(match s {
            "disable" => SslMode::Disable,
            "prefer" => SslMode::Prefer,
            "require" => SslMode::Require,
            "verify-ca" => SslMode::VerifyCa,
            "verify-full" => SslMode::VerifyFull,
            // libpq's `allow` tries without TLS first: not offered (it is never what you want).
            _ => return Err(Error::Invalid(format!("sslmode {s:?}: use disable, prefer, require, verify-ca or verify-full"))),
        })
    }

    pub fn as_str(self) -> &'static str {
        match self {
            SslMode::Disable => "disable",
            SslMode::Prefer => "prefer",
            SslMode::Require => "require",
            SslMode::VerifyCa => "verify-ca",
            SslMode::VerifyFull => "verify-full",
        }
    }
}

/// Which roots a verified connection trusts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Roots {
    /// The Mozilla roots built into mascc.
    BuiltIn,
    /// The operating system's store (`sslrootcert=system`).
    System,
    /// The PEM certificates in a file (`sslrootcert=<file>`).
    File(PathBuf),
}

/// A connection's TLS, resolved from its parameters and hosts.
#[derive(Clone)]
pub(crate) struct Tls {
    pub mode: SslMode,
    connector: Option<tokio_postgres_rustls::MakeRustlsConnect>,
}

impl std::fmt::Debug for Tls {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Tls").field("mode", &self.mode).finish_non_exhaustive()
    }
}

/// Whether every host of `config` is this machine: then no `sslmode` means `prefer`.
fn all_local(config: &postgres::Config) -> bool {
    use postgres::config::Host;
    let local = |h: &Host| match h {
        #[cfg(unix)]
        Host::Unix(_) => true,
        Host::Tcp(name) => name.eq_ignore_ascii_case("localhost") || name.parse::<std::net::IpAddr>().is_ok_and(|a| a.is_loopback()),
    };
    let addrs_local = config.get_hostaddrs().iter().all(|a| a.is_loopback());
    // No host: the client's default, localhost.
    config.get_hosts().iter().all(local) && addrs_local
}

impl Tls {
    /// The TLS for `config`, from the `sslmode` and `sslrootcert` parameters (None: not given).
    pub fn new(config: &postgres::Config, mode: Option<&str>, rootcert: Option<&str>) -> Result<Tls> {
        let mode = match mode {
            Some(m) => SslMode::parse(m)?,
            None if all_local(config) => SslMode::Prefer,
            None => SslMode::VerifyFull,
        };
        let roots = match rootcert {
            None | Some("") => None,
            Some("system") => Some(Roots::System),
            Some(path) => Some(Roots::File(PathBuf::from(path))),
        };
        // libpq: `require` with a root certificate given checks the chain, as `verify-ca`.
        let check = match mode {
            SslMode::Disable => return Ok(Tls { mode, connector: None }),
            SslMode::Require if roots.is_some() => SslMode::VerifyCa,
            m => m,
        };
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let builder = rustls::ClientConfig::builder_with_provider(provider.clone()).with_safe_default_protocol_versions().map_err(|e| Error::Invalid(format!("TLS: {e}")))?;
        let config = match check {
            SslMode::Prefer | SslMode::Require => {
                builder.dangerous().with_custom_certificate_verifier(Arc::new(Unchecked(provider.signature_verification_algorithms))).with_no_client_auth()
            }
            _ => {
                let store = Arc::new(root_store(roots.as_ref().unwrap_or(&Roots::BuiltIn))?);
                let webpki = WebPkiServerVerifier::builder_with_provider(store, provider).build().map_err(|e| Error::Invalid(format!("TLS: {e}")))?;
                if check == SslMode::VerifyCa {
                    builder.dangerous().with_custom_certificate_verifier(Arc::new(AnyName(webpki))).with_no_client_auth()
                } else {
                    builder.with_webpki_verifier(webpki).with_no_client_auth()
                }
            }
        };
        Ok(Tls { mode, connector: Some(tokio_postgres_rustls::MakeRustlsConnect::new(config)) })
    }

    /// Connect with `config` (its own `ssl_mode` is replaced by this one's).
    pub fn connect(&self, config: &postgres::Config) -> Result<postgres::Client> {
        let mut config = config.clone();
        config.ssl_mode(match self.mode {
            SslMode::Disable => postgres::config::SslMode::Disable,
            SslMode::Prefer => postgres::config::SslMode::Prefer,
            _ => postgres::config::SslMode::Require,
        });
        Ok(match &self.connector {
            None => config.connect(postgres::NoTls)?,
            Some(c) => config.connect(c.clone())?,
        })
    }
}

fn root_store(roots: &Roots) -> Result<RootCertStore> {
    let mut store = RootCertStore::empty();
    match roots {
        Roots::BuiltIn => store.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned()),
        Roots::System => {
            let found = rustls_native_certs::load_native_certs();
            let (added, _) = store.add_parsable_certificates(found.certs);
            if added == 0 {
                let why = found.errors.first().map(|e| format!(": {e}")).unwrap_or_default();
                return Err(Error::Invalid(format!("sslrootcert=system: no certificates in the system's store{why}")));
            }
        }
        Roots::File(path) => {
            let shown = path.display();
            let certs = CertificateDer::pem_file_iter(path).map_err(|e| Error::Invalid(format!("sslrootcert {shown}: {e}")))?;
            for cert in certs {
                let cert = cert.map_err(|e| Error::Invalid(format!("sslrootcert {shown}: {e}")))?;
                store.add(cert).map_err(|e| Error::Invalid(format!("sslrootcert {shown}: {e}")))?;
            }
            if store.is_empty() {
                return Err(Error::Invalid(format!("sslrootcert {shown}: no PEM certificate in it")));
            }
        }
    }
    Ok(store)
}

/// `prefer` and `require`: any certificate (the handshake's signatures are still checked, so the session is encrypted
/// to whoever holds the certificate's key; who that is goes unchecked).
#[derive(Debug)]
struct Unchecked(WebPkiSupportedAlgorithms);

impl ServerCertVerifier for Unchecked {
    fn verify_server_cert(&self, _: &CertificateDer<'_>, _: &[CertificateDer<'_>], _: &ServerName<'_>, _: &[u8], _: UnixTime) -> std::result::Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }
    fn verify_tls12_signature(&self, message: &[u8], cert: &CertificateDer<'_>, dss: &DigitallySignedStruct) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.0)
    }
    fn verify_tls13_signature(&self, message: &[u8], cert: &CertificateDer<'_>, dss: &DigitallySignedStruct) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.0)
    }
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.supported_schemes()
    }
}

/// `verify-ca`: the chain must lead to a trusted root; the host name is not checked. (The webpki verifier checks the
/// chain before the name, so a name error means the chain passed.)
#[derive(Debug)]
struct AnyName(Arc<WebPkiServerVerifier>);

impl ServerCertVerifier for AnyName {
    fn verify_server_cert(&self, end: &CertificateDer<'_>, intermediates: &[CertificateDer<'_>], name: &ServerName<'_>, ocsp: &[u8], now: UnixTime) -> std::result::Result<ServerCertVerified, rustls::Error> {
        match self.0.verify_server_cert(end, intermediates, name, ocsp, now) {
            Err(rustls::Error::InvalidCertificate(CertificateError::NotValidForName | CertificateError::NotValidForNameContext { .. })) => Ok(ServerCertVerified::assertion()),
            other => other,
        }
    }
    fn verify_tls12_signature(&self, message: &[u8], cert: &CertificateDer<'_>, dss: &DigitallySignedStruct) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        self.0.verify_tls12_signature(message, cert, dss)
    }
    fn verify_tls13_signature(&self, message: &[u8], cert: &CertificateDer<'_>, dss: &DigitallySignedStruct) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        self.0.verify_tls13_signature(message, cert, dss)
    }
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.supported_verify_schemes()
    }
}
