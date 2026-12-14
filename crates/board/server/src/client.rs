//! A client of `mascc board serve` for the command line: a connection to a project's socket (the local user,
//! §9.2), or to a server over TCP with TLS and a bearer token, carrying the connection's options on every call
//! (§10.3). Synchronous: each call runs on the client's own runtime.

use mascc_proto::board::v1 as pb;
use mascc_proto::board::v1::board_client::BoardClient;
use prost::Message;
use std::path::PathBuf;
use std::time::Duration;

/// Where the server is.
#[derive(Debug, Clone)]
pub enum Target {
    /// A project's socket (`<home>/boards/<project>/board.sock`).
    Unix(PathBuf),
    /// TCP with TLS: the address, the CA to trust (PEM; None: the web roots), the token.
    Tcp { address: mascc_proto::Address, ca: Option<Vec<u8>>, token: String },
}

/// Adds the options and the token to every call.
#[derive(Clone)]
pub struct Meta {
    options: Vec<u8>,
    token: Option<String>,
}

impl tonic::service::Interceptor for Meta {
    fn call(&mut self, mut req: tonic::Request<()>) -> Result<tonic::Request<()>, tonic::Status> {
        req.metadata_mut().insert_bin(mascc_proto::board::OPTIONS_METADATA, tonic::metadata::MetadataValue::from_bytes(&self.options));
        if let Some(t) = &self.token {
            let v = format!("Bearer {t}").parse().map_err(|_| tonic::Status::unauthenticated("the token is not ASCII"))?;
            req.metadata_mut().insert(mascc_proto::AUTHORIZATION, v);
        }
        Ok(req)
    }
}

pub type Stub = BoardClient<tonic::codegen::InterceptedService<tonic::transport::Channel, Meta>>;

/// A connection after `Open`.
pub struct Client {
    pub rt: tokio::runtime::Runtime,
    pub stub: Stub,
    pub open: pb::OpenResponse,
}

fn transport(message: String, next: &str) -> pb::BoardError {
    pb::BoardError { code: "unavailable".into(), reason: "transport".into(), message, next: next.into(), ..Default::default() }
}

impl Client {
    /// Connect and call `Open` with `options`.
    // The wire's error, as it came: a command-line client fails rarely and reports it whole.
    #[allow(clippy::result_large_err)]
    pub fn connect(target: &Target, options: pb::BoardOptions) -> Result<Client, pb::BoardError> {
        let mut c = Client::dial(target, &options)?;
        c.open = c.call(|mut s| async move { s.open(pb::OpenRequest { options: Some(options) }).await })?;
        Ok(c)
    }

    /// Connect without calling `Open` (`open` is then empty): for `DeleteBoard`, which an `Open` must not precede,
    /// since an `Open` from a caller with `manage` makes the board it names (spec/board.md §2.1, §2.12).
    #[allow(clippy::result_large_err)]
    pub fn dial(target: &Target, options: &pb::BoardOptions) -> Result<Client, pb::BoardError> {
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build().map_err(|e| transport(e.to_string(), "Retry."))?;
        let (channel, token) = match target {
            Target::Unix(path) => {
                if !path.exists() {
                    return Err(transport(
                        format!("no board server: {} does not exist", path.display()),
                        "Start one with `mascc board serve --project <project>` (it runs until stopped), or name the project with --project.",
                    ));
                }
                let p = path.clone();
                let ch = rt
                    .block_on(mascc_proto::connect_unix(mascc_proto::unix_endpoint().connect_timeout(Duration::from_secs(5)), move || std::os::unix::net::UnixStream::connect(&p)))
                    .map_err(|e| transport(format!("cannot connect to {}: {e}", path.display()), "Start `mascc board serve --project <project>`; a stale socket means its server died."))?;
                (ch, None)
            }
            Target::Tcp { address, ca, token } => {
                let ch = rt
                    .block_on(mascc_proto::connect_tls(address, ca.as_deref(), Duration::from_secs(10)))
                    .map_err(|e| transport(format!("cannot connect to {address}: {e}"), "Check the address, and that MASCC_CA names the server's certificate."))?;
                (ch, Some(token.clone()))
            }
        };
        let stub = BoardClient::with_interceptor(channel, Meta { options: options.encode_to_vec(), token });
        Ok(Client { rt, stub, open: Default::default() })
    }

    /// One call: its answer, or the board error of its failure (a transport failure as `unavailable`).
    #[allow(clippy::result_large_err)]
    pub fn call<T, F, Fut>(&self, f: F) -> Result<T, pb::BoardError>
    where
        F: FnOnce(Stub) -> Fut,
        Fut: std::future::Future<Output = Result<tonic::Response<T>, tonic::Status>>,
    {
        self.call_within(None, f)
    }

    /// One call with a deadline (None: none): past it the call is abandoned and fails as `unavailable` with
    /// reason `timeout`, so a caller on a timer (a claim's renewals) is not stopped by one stuck answer. An abandoned
    /// call may still have taken effect on the server; retry it as any `unavailable` (§4.1).
    #[allow(clippy::result_large_err)]
    pub fn call_within<T, F, Fut>(&self, deadline: Option<Duration>, f: F) -> Result<T, pb::BoardError>
    where
        F: FnOnce(Stub) -> Fut,
        Fut: std::future::Future<Output = Result<tonic::Response<T>, tonic::Status>>,
    {
        let fut = f(self.stub.clone());
        let answer = match deadline {
            None => self.rt.block_on(fut),
            // The timer is made inside the runtime, which it needs.
            Some(d) => match self.rt.block_on(async move { tokio::time::timeout(d, fut).await }) {
                Ok(a) => a,
                Err(_) => {
                    return Err(pb::BoardError {
                        code: "unavailable".into(),
                        reason: "timeout".into(),
                        message: format!("no answer within {} ms", d.as_millis()),
                        next: "Retry.".into(),
                        ..Default::default()
                    })
                }
            },
        };
        answer.map(tonic::Response::into_inner).map_err(|s| error_of(&s))
    }
}

/// The board error of a failed call: [`mascc_proto::board::error_of`], the one mapping (a lost connection is
/// `unavailable` reason `transport`, to be retried, not `internal`).
pub fn error_of(s: &tonic::Status) -> pb::BoardError {
    mascc_proto::board::error_of(s)
}
