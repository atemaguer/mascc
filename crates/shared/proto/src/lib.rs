//! The mascc.v1 definition (proto/mascc/v1/*.proto, spec/grpc.md) and the board's mascc.board.v1 ([`board`],
//! proto/mascc/board/v1, spec/board.md) as Rust. For mascc.v1: the messages ([`v1`], prost), the `Mascc`
//! service's client ([`v1::mascc_client::MasccClient`]) and server ([`v1::mascc_server`]) (tonic), the error detail
//! of a failed call ([`error_status`], [`error_of`]), and the metadata entry that carries a connection's options
//! ([`OPTIONS_METADATA`]).
//!
//! The code is generated at build time with the protoc of the protoc-bin-vendored crate: no protoc or buf is needed.
//! This crate has no mascc logic; the conversions to and from the SDK's types are mascc-stig-sdk's (`wire`).

#[allow(clippy::all, clippy::pedantic, missing_docs)]
pub mod v1 {
    tonic::include_proto!("mascc.v1");
}

/// The board (proto/mascc/board/v1, spec/board.md): its own package, separate from [`v1`] (stig). Served by
/// mascc-board-server (`mascc board serve`).
pub mod board {
    #[allow(clippy::all, clippy::pedantic, missing_docs)]
    pub mod v1 {
        tonic::include_proto!("mascc.board.v1");
    }

    use prost::Message;

    /// The package's descriptors (a serialized `google.protobuf.FileDescriptorSet`): the JSON names of the fields.
    pub const FILE_DESCRIPTOR_SET: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/mascc_board_v1_descriptor.bin"));

    /// The metadata entry of a call that carries the connection's options: a serialized [`v1::BoardOptions`]
    /// (spec/board.md §10.3).
    pub const OPTIONS_METADATA: &str = "mascc-board-options-bin";

    /// The type URL of [`v1::BoardError`] in a status's details.
    pub const ERROR_TYPE_URL: &str = "type.googleapis.com/mascc.board.v1.BoardError";

    /// The gRPC status code of a board error code (spec/board.md §11).
    pub fn status_code(code: &str) -> tonic::Code {
        use tonic::Code;
        match code {
            "invalid" => Code::InvalidArgument,
            "not-found" => Code::NotFound,
            "conflict" => Code::Aborted,
            "claim-lost" | "not-claimable" | "wrong-state" | "terminal" | "cycle" => Code::FailedPrecondition,
            "compacted" => Code::OutOfRange,
            "unauthenticated" => Code::Unauthenticated,
            "forbidden" => Code::PermissionDenied,
            "exhausted" => Code::ResourceExhausted,
            "unsupported" => Code::Unimplemented,
            "unavailable" => Code::Unavailable,
            _ => Code::Internal,
        }
    }

    /// A failed call's status: the gRPC code of `e.code`, its message, and `e` in the details.
    pub fn error_status(e: v1::BoardError) -> tonic::Status {
        let code = status_code(&e.code);
        let message = e.message.clone();
        let details = super::RpcStatus { code: code as i32, message: message.clone(), details: vec![prost_types::Any { type_url: ERROR_TYPE_URL.into(), value: e.encode_to_vec() }] };
        tonic::Status::with_details(code, message, details.encode_to_vec().into())
    }

    /// The board error in a failed call's details, if it has one (a status without it comes from the transport).
    pub fn error_detail(s: &tonic::Status) -> Option<v1::BoardError> {
        let st = super::RpcStatus::decode(s.details()).ok()?;
        st.details.iter().find(|a| a.type_url == ERROR_TYPE_URL).and_then(|a| v1::BoardError::decode(a.value.as_slice()).ok())
    }

    /// The board error of a failed call: from its details, else one made from the status. A status without the
    /// detail came from the transport, not the server: one whose connection failed or was lost (`Unknown`,
    /// `Unavailable`, `Cancelled`: the server stopped or restarted, a reset) is `unavailable` reason `transport`, to be
    /// retried, not `internal`. The SDKs map it the same way (docs/sdk.md).
    pub fn error_of(s: &tonic::Status) -> v1::BoardError {
        if let Some(e) = error_detail(s) {
            return e;
        }
        if super::lost_connection(s) {
            let what = if s.message().is_empty() { s.code().to_string() } else { s.message().to_string() };
            return v1::BoardError {
                code: "unavailable".into(),
                reason: "transport".into(),
                message: format!("the connection to the board server failed or was lost: {what}"),
                next: "Retry (with the same idempotency key, if any); if the server stopped, start it with `mascc board serve --project <project>`.".into(),
                ..Default::default()
            };
        }
        let (code, next) = match s.code() {
            tonic::Code::DeadlineExceeded => ("unavailable", "Retry with the same idempotency key."),
            tonic::Code::Unauthenticated => ("unauthenticated", "Get a fresh token."),
            tonic::Code::PermissionDenied => ("forbidden", "Ask a manager of the board for the grant."),
            tonic::Code::Unimplemented => ("unsupported", "Use a server that has this call."),
            _ => ("internal", "Report it; retry with the same idempotency key."),
        };
        v1::BoardError { code: code.into(), message: format!("mascc board serve: {}: {}", s.code(), s.message()), next: next.into(), ..Default::default() }
    }
}

use prost::Message;

/// The definition's descriptors (a serialized `google.protobuf.FileDescriptorSet`): the JSON names of the fields.
pub const FILE_DESCRIPTOR_SET: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/mascc_v1_descriptor.bin"));

/// The metadata entry of a call that carries the connection's options: a serialized [`v1::ConnectionOptions`].
pub const OPTIONS_METADATA: &str = "mascc-options-bin";

/// The type URL of [`v1::MasccError`] in a status's details.
pub const ERROR_TYPE_URL: &str = "type.googleapis.com/mascc.v1.MasccError";

/// google.rpc (proto/google/rpc/status.proto, vendored from googleapis): the envelope of a failed call's details.
#[allow(clippy::all, clippy::pedantic, missing_docs)]
pub mod google_rpc {
    tonic::include_proto!("google.rpc");
}

/// google.rpc.Status: what the `grpc-status-details-bin` trailer holds.
pub use google_rpc::Status as RpcStatus;

/// The gRPC status code of a mascc error code (spec/grpc.md, "Errors").
pub fn status_code(code: &str) -> tonic::Code {
    use tonic::Code;
    match code {
        "invalid" | "policy" | "not-a-repository" | "not-a-workspace" => Code::InvalidArgument,
        "not-enabled" | "no-target" | "no-transaction" | "uncommitted-off" | "workspace-broken" => Code::FailedPrecondition,
        "unsupported" => Code::Unimplemented,
        "lease-expired" => Code::NotFound,
        "conflict" => Code::Aborted,
        "compacted" => Code::OutOfRange,
        "unauthenticated" => Code::Unauthenticated,
        "forbidden" => Code::PermissionDenied,
        "unavailable" => Code::Unavailable,
        _ => Code::Internal,
    }
}

/// A failed call's status: the gRPC code of `e.code`, its message, and `e` in the details.
pub fn error_status(e: v1::MasccError) -> tonic::Status {
    let code = status_code(&e.code);
    let message = e.message.clone();
    let details = RpcStatus { code: code as i32, message: message.clone(), details: vec![prost_types::Any { type_url: ERROR_TYPE_URL.into(), value: e.encode_to_vec() }] };
    tonic::Status::with_details(code, message, details.encode_to_vec().into())
}

/// The mascc error in a failed call's details, if it has one. Every error the service answers has one; a status
/// without it comes from the transport (no server, a connection lost) or from a server without the call.
pub fn error_detail(s: &tonic::Status) -> Option<v1::MasccError> {
    let st = RpcStatus::decode(s.details()).ok()?;
    st.details.iter().find(|a| a.type_url == ERROR_TYPE_URL).and_then(|a| v1::MasccError::decode(a.value.as_slice()).ok())
}

/// Whether a status without mascc's error detail is a connection that failed or was lost (the server stopped or
/// restarted, a reset): `Unknown`, `Unavailable` or `Cancelled`. Such a call is retried, not reported as internal.
pub fn lost_connection(s: &tonic::Status) -> bool {
    matches!(s.code(), tonic::Code::Unknown | tonic::Code::Unavailable | tonic::Code::Cancelled)
}

/// The mascc error of a failed call: from its details, else one made from the status: "unavailable" when the server
/// could not be reached or the connection was lost ([`lost_connection`]) or did not answer in time (retry it),
/// "internal" for another status.
pub fn error_of(s: &tonic::Status) -> v1::MasccError {
    if let Some(e) = error_detail(s) {
        return e;
    }
    if lost_connection(s) {
        let what = if s.message().is_empty() { s.code().to_string() } else { s.message().to_string() };
        return v1::MasccError { code: "unavailable".into(), message: format!("the connection to mascc serve failed or was lost (retry): {what}"), ..Default::default() };
    }
    let code = match s.code() {
        tonic::Code::DeadlineExceeded => "unavailable",
        tonic::Code::Unauthenticated => "unauthenticated",
        tonic::Code::PermissionDenied => "forbidden",
        _ => "internal",
    };
    v1::MasccError { code: code.into(), message: format!("mascc serve: {}: {}", s.code(), s.message()), ..Default::default() }
}

/// An endpoint for [`connect_unix`]: the URI is a placeholder (the connector decides where to connect); set timeouts
/// on it as on any endpoint.
pub fn unix_endpoint() -> tonic::transport::Endpoint {
    tonic::transport::Endpoint::from_static("http://mascc.invalid")
}

/// Connect `endpoint` through `connect`, which makes each connection to the Unix socket (it is called again after a
/// drop).
pub async fn connect_unix<F>(endpoint: tonic::transport::Endpoint, connect: F) -> Result<tonic::transport::Channel, tonic::transport::Error>
where
    F: Fn() -> std::io::Result<std::os::unix::net::UnixStream> + Send + Sync + Clone + 'static,
{
    endpoint
        .connect_with_connector(tower::service_fn(move |_: tonic::codegen::http::Uri| {
            let connect = connect.clone();
            async move {
                let s = connect()?;
                s.set_nonblocking(true)?;
                Ok::<_, std::io::Error>(hyper_util::rt::TokioIo::new(tokio::net::UnixStream::from_std(s)?))
            }
        }))
        .await
}

/// Where a gRPC server listens, or a client connects: the one place an address is decided (spec/grpc.md,
/// "Transport"). A Unix socket (local clients; its file mode is the authentication), or TCP, always with TLS and a
/// bearer token (clients on other machines).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Address {
    /// A Unix domain socket.
    Unix(std::path::PathBuf),
    /// A TCP address (`host` as given: a name, an IPv4 address, or an IPv6 address without brackets) served with TLS.
    Tcp { host: String, port: u16 },
}

impl Address {
    /// `unix:<path>` (or an absolute path); `https://<host>:<port>`, `tcp://<host>:<port>`, `tcp:<host>:<port>` or
    /// `<host>:<port>` (TCP with TLS; an IPv6 host in brackets). Errors name what is wrong.
    pub fn parse(s: &str) -> Result<Address, String> {
        let s = s.trim();
        if let Some(p) = s.strip_prefix("unix:") {
            if p.is_empty() {
                return Err("unix: needs a path".into());
            }
            return Ok(Address::Unix(p.into()));
        }
        if s.starts_with('/') {
            return Ok(Address::Unix(s.into()));
        }
        let hostport = ["https://", "tcp://", "tls://", "tcp:"].iter().find_map(|p| s.strip_prefix(p));
        let scheme_less = hostport.is_none();
        let hp = hostport.unwrap_or(s).trim_end_matches('/');
        let (host, port) = if let Some(rest) = hp.strip_prefix('[') {
            let (h, p) = rest.split_once("]:").ok_or_else(|| format!("not an address: {s} (an IPv6 host is [host]:port)"))?;
            (h.to_string(), p)
        } else {
            match hp.rsplit_once(':') {
                Some((h, p)) if !h.is_empty() && !h.contains(':') => (h.to_string(), p),
                _ if scheme_less => {
                    return Err(match s.split_once(':') {
                        Some((scheme, _)) if !scheme.is_empty() && !scheme.contains('.') => format!("{scheme}: addresses are not supported (unix:<path>, or <host>:<port> for TCP with TLS)"),
                        _ => format!("not an address: {s} (unix:<path>, or <host>:<port> for TCP with TLS)"),
                    })
                }
                _ => return Err(format!("not an address: {s} (the TCP form is <host>:<port>)")),
            }
        };
        let port: u16 = port.parse().ok().ok_or_else(|| format!("not a port: {port} (in {s})"))?;
        Ok(Address::Tcp { host, port })
    }

    /// Whether it is TCP (another machine's server, with TLS and a token).
    pub fn is_tcp(&self) -> bool {
        matches!(self, Address::Tcp { .. })
    }

    /// The URI a TCP client connects to (`https://host:port`).
    pub fn uri(&self) -> Option<String> {
        match self {
            Address::Tcp { host, port } if host.contains(':') => Some(format!("https://[{host}]:{port}")),
            Address::Tcp { host, port } => Some(format!("https://{host}:{port}")),
            Address::Unix(_) => None,
        }
    }
}

impl std::fmt::Display for Address {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Address::Unix(p) => write!(f, "unix:{}", p.display()),
            Address::Tcp { .. } => write!(f, "{}", self.uri().unwrap_or_default()),
        }
    }
}

/// The metadata entry of a call over TCP that carries its token: `authorization: Bearer <token>`.
pub const AUTHORIZATION: &str = "authorization";

/// The metadata entries a gateway (`mascc gateway`) adds to each call it relays from a sandbox: the sandbox's identity,
/// as the operator configured it (spec/grpc.md "Gateways"). The coordinator believes them only on a call whose token
/// is a gateway's; it ignores them on any other call. Values are ASCII (a gateway refuses other names).
pub const IDENTITY_USER: &str = "mascc-identity-user";
/// The agent of the sandbox (see [`IDENTITY_USER`]).
pub const IDENTITY_AGENT: &str = "mascc-identity-agent";
/// The sandbox's id (see [`IDENTITY_USER`]): the machine of its workspaces.
pub const IDENTITY_SANDBOX: &str = "mascc-identity-sandbox";
/// Every identity entry, so that a gateway can drop what a sandbox sent itself.
pub const IDENTITY_METADATA: &[&str] = &[IDENTITY_USER, IDENTITY_AGENT, IDENTITY_SANDBOX];

/// The endpoint of a server over TCP with TLS, as [`connect_tls`] connects to it (for a channel that connects when it
/// is first used: `connect_lazy`).
pub fn tls_endpoint(address: &Address, ca_pem: Option<&[u8]>, connect_timeout: std::time::Duration) -> Result<tonic::transport::Endpoint, String> {
    let (Some(uri), Address::Tcp { host, .. }) = (address.uri(), address) else { return Err(format!("{address} is not a TCP address")) };
    let mut tls = tonic::transport::ClientTlsConfig::new().domain_name(host.clone());
    tls = match ca_pem {
        Some(pem) => tls.ca_certificate(tonic::transport::Certificate::from_pem(pem)),
        None => tls.with_webpki_roots(),
    };
    Ok(tonic::transport::Endpoint::from_shared(uri).map_err(|e| e.to_string())?.tls_config(tls).map_err(|e| e.to_string())?.connect_timeout(connect_timeout))
}

/// Connect to a server over TCP with TLS: its certificate must be signed by `ca_pem` (PEM: one or more
/// certificates; a self-signed server certificate is its own CA), else by the usual web roots when None. The name the
/// certificate must have is the address's host.
pub async fn connect_tls(address: &Address, ca_pem: Option<&[u8]>, connect_timeout: std::time::Duration) -> Result<tonic::transport::Channel, String> {
    let endpoint = tls_endpoint(address, ca_pem, connect_timeout)?;
    endpoint.connect().await.map_err(|e| {
        // tonic's transport error hides the cause (a refused connection, a certificate that is not trusted): name it.
        let mut msg = e.to_string();
        let mut src = std::error::Error::source(&e);
        while let Some(s) = src {
            msg = format!("{msg}: {s}");
            src = s.source();
        }
        msg
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_error_round_trips_through_a_status() {
        let e = v1::MasccError { code: "conflict".into(), message: "main moved".into(), target: Some("main".into()), target_tip: Some("abc".into()), revision: Some(7), compact_revision: None };
        let s = error_status(e.clone());
        assert_eq!(s.code(), tonic::Code::Aborted);
        assert_eq!(error_of(&s), e);
        let plain = tonic::Status::unavailable("gone");
        assert_eq!(error_of(&plain).code, "unavailable");
        assert_eq!(error_detail(&plain), None);
    }

    #[test]
    fn a_board_error_round_trips_through_a_status() {
        use board::v1::BoardError;
        let e = BoardError {
            code: "claim-lost".into(),
            reason: "taken".into(),
            message: "the task was claimed again".into(),
            next: "Stop working on the task.".into(),
            revision: 9,
            holder: Some("fx via ada".into()),
            ..Default::default()
        };
        let s = board::error_status(e.clone());
        assert_eq!(s.code(), tonic::Code::FailedPrecondition);
        assert_eq!(board::error_of(&s), e);
        // A mascc.v1 error is not a board error, nor the other way round.
        assert_eq!(error_detail(&s), None);
        assert_eq!(board::error_detail(&error_status(v1::MasccError { code: "conflict".into(), ..Default::default() })), None);
        assert_eq!(board::error_of(&tonic::Status::unavailable("gone")).code, "unavailable");
        for (code, status) in [("conflict", tonic::Code::Aborted), ("compacted", tonic::Code::OutOfRange), ("exhausted", tonic::Code::ResourceExhausted), ("not-found", tonic::Code::NotFound), ("nonsense", tonic::Code::Internal)] {
            assert_eq!(board::status_code(code), status, "{code}");
        }
    }

    #[test]
    fn a_lost_connection_is_unavailable_not_internal() {
        let lost = [tonic::Status::unknown("h2 protocol error: error reading a body from connection"), tonic::Status::unavailable(""), tonic::Status::cancelled("stream reset")];
        for s in &lost {
            let b = board::error_of(s);
            assert_eq!((b.code.as_str(), b.reason.as_str()), ("unavailable", "transport"), "{s:?}");
            assert!(b.next.starts_with("Retry"), "{}", b.next);
            assert!(!b.message.is_empty());
            assert_eq!(error_of(s).code, "unavailable", "{s:?}");
        }
        for s in [tonic::Status::internal("boom"), tonic::Status::invalid_argument("x")] {
            assert_eq!(board::error_of(&s).code, "internal");
            assert_eq!(error_of(&s).code, "internal");
        }
        // The server's own error keeps its code, whatever the status code.
        let mine = board::error_status(board::v1::BoardError { code: "unavailable".into(), reason: "shutting-down".into(), ..Default::default() });
        assert_eq!(board::error_of(&mine).reason, "shutting-down");
    }

    #[test]
    fn the_board_descriptors_have_the_json_names_and_no_mascc_v1() {
        let set = prost_types::FileDescriptorSet::decode(board::FILE_DESCRIPTOR_SET).unwrap();
        let names: Vec<&str> = set.file.iter().map(|f| f.name()).collect();
        assert!(names.contains(&"mascc/board/v1/board.proto"), "{names:?}");
        for f in &set.file {
            assert!(!f.name().starts_with("mascc/v1/"), "{}", f.name());
            assert!(f.dependency.iter().all(|d| !d.starts_with("mascc/v1/")), "{} imports mascc.v1", f.name());
        }
        let board = set.file.iter().find(|f| f.name() == "mascc/board/v1/board.proto").unwrap();
        let service = &board.service[0];
        assert_eq!(service.name(), "Board");
        let events = service.method.iter().find(|m| m.name() == "Events").unwrap();
        assert!(events.server_streaming());
        // No field may be named `from` (a Python keyword), in any message of the package.
        for f in &set.file {
            for m in &f.message_type {
                for field in &m.field {
                    assert_ne!(field.name(), "from", "{}.{}", m.name(), field.name());
                }
            }
        }
    }

    #[test]
    fn addresses() {
        assert_eq!(Address::parse("unix:/a/b.sock"), Ok(Address::Unix("/a/b.sock".into())));
        assert_eq!(Address::parse("/a/b.sock"), Ok(Address::Unix("/a/b.sock".into())));
        assert!(Address::parse("unix:").is_err());
        assert_eq!(Address::Unix("/x".into()).to_string(), "unix:/x");
        let tcp = Address::Tcp { host: "127.0.0.1".into(), port: 7000 };
        for s in ["tcp:127.0.0.1:7000", "tcp://127.0.0.1:7000", "https://127.0.0.1:7000/", "127.0.0.1:7000"] {
            assert_eq!(Address::parse(s), Ok(tcp.clone()), "{s}");
        }
        assert_eq!(tcp.to_string(), "https://127.0.0.1:7000");
        assert_eq!(Address::parse("[::1]:7443"), Ok(Address::Tcp { host: "::1".into(), port: 7443 }));
        assert_eq!(Address::parse("localhost:7443").unwrap().uri().as_deref(), Some("https://localhost:7443"));
        assert!(Address::parse("ftp://h:21").unwrap_err().contains("not supported"));
        assert!(Address::parse("localhost:x").is_err());
        assert!(Address::parse("localhost").is_err());
    }
}
