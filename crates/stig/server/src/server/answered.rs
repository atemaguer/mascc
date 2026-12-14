//! Every call the server takes gets an answer, unless the server is exiting (spec/grpc.md "Starting and exiting",
//! "A call the server cannot finish").
//!
//! [`Answered`] sits around the service on each connection. A call whose handler panics (on the async threads, or in
//! the blocking closure it runs: [`super::blocking`] carries the panic over) is answered with `internal`, whose message
//! names the call and says why; the same line goes to errors.log and to serve.log (the server's stderr). A call whose
//! blocking closure the runtime cancels while the server is not exiting is answered by [`super::blocking`] the same
//! way. Each connection keeps the calls it has not answered yet ([`Pending`]): when it ends with an error (a protocol
//! error, GOAWAY, an I/O error), the error and those calls are logged, with their names; when the client closes it
//! in the middle of a call, serve.log says so. Only a server that is exiting closes connections without a word.
//!
//! `MASCC_TEST_SERVE_PANIC=<Call>` (tests only, spec/grpc.md): that call's handler panics in the blocking pool, as a
//! bug would.

use super::grpc::status;
use super::{err, log_line, Shared};
use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

/// The environment variable of the test-only panic: the name of the call (e.g. `Commit`) whose handler panics.
pub(crate) const TEST_PANIC: &str = "MASCC_TEST_SERVE_PANIC";

/// The calls of one connection that have no answer yet, by a number of their own: their names (`Commit`).
#[derive(Clone, Default)]
pub(super) struct Pending {
    calls: Arc<Mutex<(u64, BTreeMap<u64, String>)>>,
}

impl Pending {
    fn add(&self, name: &str) -> Taken {
        let mut c = self.calls.lock().unwrap_or_else(|p| p.into_inner());
        c.0 += 1;
        let id = c.0;
        c.1.insert(id, name.to_string());
        Taken { pending: self.clone(), id }
    }

    /// The names of the calls without an answer, in the order they came.
    pub(super) fn names(&self) -> Vec<String> {
        self.calls.lock().unwrap_or_else(|p| p.into_inner()).1.values().cloned().collect()
    }
}

/// A call taken: it leaves [`Pending`] when its answer is made (or its handler is dropped).
struct Taken {
    pending: Pending,
    id: u64,
}

impl Drop for Taken {
    fn drop(&mut self) {
        self.pending.calls.lock().unwrap_or_else(|p| p.into_inner()).1.remove(&self.id);
    }
}

/// The name of a call from its path (`/mascc.v1.Mascc/Commit` → `Commit`).
pub(super) fn call_name(path: &str) -> &str {
    path.rsplit('/').next().filter(|n| !n.is_empty()).unwrap_or(path)
}

/// What a panic said.
fn panic_message(p: &(dyn std::any::Any + Send)) -> String {
    p.downcast_ref::<&str>().map(|s| s.to_string()).or_else(|| p.downcast_ref::<String>().cloned()).unwrap_or_else(|| "(no message)".into())
}

/// The service of one connection, with every call answered (see the module's text).
#[derive(Clone)]
pub(super) struct Answered<S> {
    inner: S,
    sh: Arc<Shared>,
    pending: Pending,
}

impl<S> Answered<S> {
    pub(super) fn new(inner: S, sh: Arc<Shared>, pending: Pending) -> Answered<S> {
        Answered { inner, sh, pending }
    }
}

type Reply<E> = Result<http::Response<tonic::body::Body>, E>;

impl<S, B, RB> tower::Service<http::Request<B>> for Answered<S>
where
    S: tower::Service<http::Request<B>, Response = http::Response<RB>> + Send + 'static,
    S::Future: Send + 'static,
    S::Error: Send + 'static,
    B: Send + 'static,
    RB: http_body::Body<Data = bytes::Bytes> + Send + 'static,
    RB::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    type Response = http::Response<tonic::body::Body>;
    type Error = S::Error;
    type Future = Pin<Box<dyn Future<Output = Reply<S::Error>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), S::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, req: http::Request<B>) -> Self::Future {
        let name = call_name(req.uri().path()).to_string();
        let taken = self.pending.add(&name);
        let sh = self.sh.clone();
        let handler: Pin<Box<dyn Future<Output = Reply<S::Error>> + Send>> = if sh.test_panic.as_deref() == Some(name.as_str()) {
            let n = name.clone();
            Box::pin(async move {
                let _ = super::blocking(move || -> Result<(), super::WireError> { panic!("{}: the handler of '{n}' panics (a test)", TEST_PANIC) }).await;
                unreachable!("the blocking closure panicked")
            })
        } else {
            let f = self.inner.call(req);
            Box::pin(async move { f.await.map(|r| r.map(tonic::body::Body::new)) })
        };
        Box::pin(async move {
            let r = CatchUnwind(handler).await;
            drop(taken);
            match r {
                Ok(r) => r,
                Err(p) => {
                    let why = panic_message(p.as_ref());
                    log_line(&sh, &format!("mascc serve: '{name}' failed: its handler panicked ({why}); the call is answered with an internal error"), true);
                    let e = err("internal", format!("mascc serve could not finish '{name}': its handler panicked ({why}). This is a bug in mascc; the server goes on, and errors.log in the state directory has the line. Whether the call changed anything before it panicked is not known."));
                    Ok(status(&sh, e).into_http())
                }
            }
        })
    }
}

/// A future whose panic is caught: Err with the panic's payload.
struct CatchUnwind<F>(Pin<Box<F>>)
where
    F: Future + ?Sized;

impl<F: Future + ?Sized> Future for CatchUnwind<F> {
    type Output = Result<F::Output, Box<dyn std::any::Any + Send>>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let f = self.0.as_mut();
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f.poll(cx))) {
            Ok(Poll::Pending) => Poll::Pending,
            Ok(Poll::Ready(r)) => Poll::Ready(Ok(r)),
            Err(p) => Poll::Ready(Err(p)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_of_calls() {
        assert_eq!(call_name("/mascc.v1.Mascc/Commit"), "Commit");
        assert_eq!(call_name("/"), "/");
    }

    #[test]
    fn a_call_leaves_the_pending_ones_when_its_answer_is_made() {
        let p = Pending::default();
        let a = p.add("Commit");
        let b = p.add("Hook");
        assert_eq!(p.names(), ["Commit", "Hook"]);
        drop(a);
        assert_eq!(p.names(), ["Hook"]);
        drop(b);
        assert!(p.names().is_empty());
    }

    #[tokio::test]
    async fn a_panic_is_caught_with_its_message() {
        let r = CatchUnwind(Box::pin(async { panic!("boom {}", 1) })).await;
        let p: Box<dyn std::any::Any + Send> = match r {
            Err(p) => p,
            Ok(()) => unreachable!(),
        };
        assert_eq!(panic_message(p.as_ref()), "boom 1");
        assert!(CatchUnwind(Box::pin(async { 7 })).await.is_ok_and(|v| v == 7));
    }
}
