//! What a client sends, as the HTTP/2 layer (h2, under hyper and tonic) should see it: two things h2 refuses that
//! a real client sends are fixed here, between the socket and h2. Every connection of the server (the Unix socket, TCP
//! with TLS) and of a gateway passes through [`Inbound`].
//!
//! **Empty DATA frames that end nothing.** h2 (0.4.17 and later) ends a connection whose client sent more than 100
//! DATA frames that are empty and do not end their stream (GOAWAY, ENHANCE_YOUR_CALM, `too_many_data_frames`), over
//! the connection's whole life. Bun's HTTP/2 client (grpc-js under Bun: an embedder's relay) sends one with every call
//! (HEADERS, DATA with the message, an empty DATA, an empty DATA with END_STREAM), so its 101st call on a connection
//! lost the connection: the relay's `commit` after a turn of 88 hook events ("Connection dropped", nothing in the
//! server's logs). Such a frame carries nothing (no data, no padding, nothing flow control counts, no flag): it is
//! dropped here, so h2 never sees it. Every other frame, and h2's limits on them, are untouched.
//!
//! **Any `:authority`** (spec/grpc.md, "Transport"). h2 resets a request whose `:authority` is not a valid URI
//! authority (RST_STREAM, PROTOCOL_ERROR). On a Unix socket the authority means nothing, and clients send what their
//! target gives them: grpcio sends the socket's path, percent-encoded (`unix:/tmp/x/grpc.sock` becomes
//! `tmp%2Fx%2Fgrpc.sock`), which is not one. Such an authority is rewritten to `localhost` before h2 sees it.
//!
//! How: the client's header blocks are HPACK-compressed against a dynamic table that only the client's encoder and
//! the server's decoder share, so one field cannot be replaced in place. The first header block of a connection
//! decides: if its `:authority` is valid or absent (tonic, grpc-js, any client with a host name), the header blocks
//! of the connection pass untouched from then on (only the frames' headers are read, for the empty DATA frames).
//! Otherwise every header block of the connection is decoded here (with the client's dynamic table) and encoded
//! again as literals that index nothing, so h2's decoder table stays empty and in step, with the authority replaced.
//! Every other frame passes as it is.

use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

const PREFACE: &[u8] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";
const DATA: u8 = 0x0;
const HEADERS: u8 = 0x1;
const CONTINUATION: u8 = 0x9;
const END_STREAM: u8 = 0x1;
const END_HEADERS: u8 = 0x4;
const PADDED: u8 = 0x8;
const PRIORITY: u8 = 0x20;
/// The largest frame the server accepts (SETTINGS_MAX_FRAME_SIZE: hyper's default, the protocol's minimum). Frames
/// written here are no larger; a client's larger frame is passed on for h2 to refuse.
const MAX_FRAME: usize = 16_384;
/// A header block (with its CONTINUATION frames) larger than this is passed on as it is, for h2 to refuse.
const MAX_BLOCK: usize = 1 << 20;
/// What a request whose authority is not a valid one gets instead.
pub(super) const REPLACEMENT: &str = "localhost";

enum Mode {
    /// Before the client's connection preface.
    Preface,
    /// Reading frames; the first header block decides.
    Undecided,
    /// Every header block re-encoded, with its authority replaced.
    Rewrite(Box<loona_hpack::Decoder<'static>>),
    /// Every frame passes as it is (but the empty DATA frames that end nothing); `left`: the bytes of the current
    /// frame's payload still to pass.
    Through { left: usize },
    /// Everything passes as it is: what follows the client's end, or bytes that are not HTTP/2.
    Raw,
}

/// A client's stream as the HTTP/2 layer should see it: the same bytes, except that the empty DATA frames that end
/// nothing are dropped, and a client whose `:authority` is not a valid URI authority has it replaced by `localhost`
/// (see the module's text).
pub(crate) struct Inbound<S> {
    inner: S,
    mode: Mode,
    /// Read from the client, not yet looked at.
    raw: Vec<u8>,
    /// Ready for the HTTP/2 layer, from `out[done..]`.
    out: Vec<u8>,
    done: usize,
    eof: bool,
}

impl<S> Inbound<S> {
    pub(crate) fn new(inner: S) -> Inbound<S> {
        Inbound { inner, mode: Mode::Preface, raw: Vec::new(), out: Vec::new(), done: 0, eof: false }
    }

    /// Move what can be decided from `raw` to `out`.
    fn process(&mut self) {
        loop {
            match self.mode {
                Mode::Raw => {
                    self.out.append(&mut self.raw);
                    return;
                }
                Mode::Through { ref mut left } => {
                    if *left > 0 {
                        let n = (*left).min(self.raw.len());
                        *left -= n;
                        self.out.extend(self.raw.drain(..n));
                        if *left > 0 {
                            return;
                        }
                        continue;
                    }
                    let Some(h) = frame_header(&self.raw) else { return };
                    if !ends_nothing(&h) {
                        *left = h.len;
                        self.out.extend_from_slice(&self.raw[..9]);
                    }
                    self.raw.drain(..9);
                }
                Mode::Preface => {
                    if self.raw.len() < PREFACE.len() {
                        return;
                    }
                    self.mode = if self.raw.starts_with(PREFACE) { Mode::Undecided } else { Mode::Raw };
                    self.out.extend(self.raw.drain(..PREFACE.len()));
                }
                Mode::Undecided | Mode::Rewrite(_) => match self.next_unit() {
                    Unit::Incomplete => return,
                    Unit::Giveup => self.mode = Mode::Through { left: 0 },
                    Unit::Frame(n) => self.out.extend(self.raw.drain(..n)),
                    Unit::Drop(n) => drop(self.raw.drain(..n)),
                    Unit::Block(b) => self.block(b),
                },
            }
        }
    }

    /// A complete header block: decide, or re-encode it with its authority replaced.
    fn block(&mut self, b: Block) {
        let decoded = match &mut self.mode {
            Mode::Rewrite(d) => d.decode(&b.fragment),
            _ => {
                let mut d = Box::new(loona_hpack::Decoder::new());
                // The server's SETTINGS_HEADER_TABLE_SIZE: h2's default.
                d.set_max_allowed_table_size(4096);
                match d.decode(&b.fragment) {
                    Ok(fields) if fields.iter().any(|(n, v)| invalid_authority(n, v)) => {
                        self.mode = Mode::Rewrite(d);
                        Ok(fields)
                    }
                    // A valid authority or none, or not HPACK we can read (h2 answers it): pass the header blocks on.
                    _ => {
                        self.mode = Mode::Through { left: 0 };
                        return;
                    }
                }
            }
        };
        let Ok(fields) = decoded else {
            // h2's table can't follow the client's from here: pass the rest on, h2 ends the connection.
            self.mode = Mode::Through { left: 0 };
            return;
        };
        self.raw.drain(..b.len);
        let mut block = Vec::with_capacity(b.fragment.len() + 64);
        for (name, value) in &fields {
            literal(&mut block, name, if invalid_authority(name, value) { REPLACEMENT.as_bytes() } else { value });
        }
        write_frames(&mut self.out, &b, &block);
    }

    /// The next unit of `raw`: a frame to pass on, or a header block with its CONTINUATION frames.
    fn next_unit(&self) -> Unit {
        let Some(h) = frame_header(&self.raw) else { return Unit::Incomplete };
        if h.len > MAX_BLOCK {
            return Unit::Giveup;
        }
        if self.raw.len() < 9 + h.len {
            return Unit::Incomplete;
        }
        if ends_nothing(&h) {
            return Unit::Drop(9);
        }
        if h.kind != HEADERS {
            return Unit::Frame(9 + h.len);
        }
        let payload = &self.raw[9..9 + h.len];
        let mut start = 0;
        let mut end = payload.len();
        if h.flags & PADDED != 0 {
            let Some(&pad) = payload.first() else { return Unit::Giveup };
            start = 1;
            end = match end.checked_sub(usize::from(pad)) {
                Some(e) if e >= start => e,
                _ => return Unit::Giveup,
            };
        }
        let mut priority = None;
        if h.flags & PRIORITY != 0 {
            if end < start + 5 {
                return Unit::Giveup;
            }
            priority = Some(payload[start..start + 5].try_into().expect("5 bytes"));
            start += 5;
        }
        let mut fragment = payload[start..end].to_vec();
        let mut at = 9 + h.len;
        let mut last = h.flags;
        while last & END_HEADERS == 0 {
            let Some(c) = frame_header(&self.raw[at..]) else { return Unit::Incomplete };
            if c.kind != CONTINUATION || c.stream != h.stream || fragment.len() + c.len > MAX_BLOCK {
                return Unit::Giveup;
            }
            if self.raw.len() < at + 9 + c.len {
                return Unit::Incomplete;
            }
            fragment.extend_from_slice(&self.raw[at + 9..at + 9 + c.len]);
            last = c.flags;
            at += 9 + c.len;
        }
        Unit::Block(Block { len: at, stream: h.stream, end_stream: h.flags & END_STREAM != 0, priority, fragment })
    }
}

/// A complete header block of `raw`: its first `len` bytes, the HEADERS frame and its CONTINUATION frames.
struct Block {
    len: usize,
    stream: u32,
    end_stream: bool,
    priority: Option<[u8; 5]>,
    /// The header block fragments, joined, without padding or priority.
    fragment: Vec<u8>,
}

enum Unit {
    /// More bytes are needed.
    Incomplete,
    /// Not something to rewrite (malformed, too large): pass everything on from here.
    Giveup,
    /// A frame of this length, to pass on.
    Frame(usize),
    /// A frame of this length, to drop: an empty DATA frame that ends nothing.
    Drop(usize),
    Block(Block),
}

/// An empty DATA frame that does not end its stream: no data, no padding (its length is 0), nothing flow control
/// counts. It means nothing, and h2 ends the connection after 100 of them (see the module's text).
fn ends_nothing(h: &FrameHeader) -> bool {
    h.kind == DATA && h.len == 0 && h.flags & END_STREAM == 0
}

fn invalid_authority(name: &[u8], value: &[u8]) -> bool {
    name == b":authority" && http::uri::Authority::try_from(value).is_err()
}

struct FrameHeader {
    len: usize,
    kind: u8,
    flags: u8,
    stream: u32,
}

fn frame_header(b: &[u8]) -> Option<FrameHeader> {
    let h = b.get(..9)?;
    Some(FrameHeader {
        len: usize::from(h[0]) << 16 | usize::from(h[1]) << 8 | usize::from(h[2]),
        kind: h[3],
        flags: h[4],
        stream: u32::from_be_bytes([h[5], h[6], h[7], h[8]]) & 0x7fff_ffff,
    })
}

/// A field as a literal without indexing, with a new name (RFC 7541 §6.2.2): it changes no table.
fn literal(out: &mut Vec<u8>, name: &[u8], value: &[u8]) {
    out.push(0);
    for s in [name, value] {
        integer(out, s.len(), 7, 0);
        out.extend_from_slice(s);
    }
}

/// An HPACK integer (RFC 7541 §5.1) with a `prefix`-bit prefix; `high` holds the first byte's other bits.
fn integer(out: &mut Vec<u8>, mut n: usize, prefix: u32, high: u8) {
    let max = (1usize << prefix) - 1;
    if n < max {
        out.push(high | n as u8);
        return;
    }
    out.push(high | max as u8);
    n -= max;
    while n >= 128 {
        out.push((n % 128) as u8 | 0x80);
        n /= 128;
    }
    out.push(n as u8);
}

/// A header block as a HEADERS frame and as many CONTINUATION frames as it needs, each at most [`MAX_FRAME`].
fn write_frames(out: &mut Vec<u8>, b: &Block, block: &[u8]) {
    let prio = b.priority.map_or(0, |_| 5);
    let first = block.len().min(MAX_FRAME - prio);
    let mut flags = if b.end_stream { END_STREAM } else { 0 } | if b.priority.is_some() { PRIORITY } else { 0 };
    if first == block.len() {
        flags |= END_HEADERS;
    }
    frame(out, prio + first, HEADERS, flags, b.stream);
    if let Some(p) = b.priority {
        out.extend_from_slice(&p);
    }
    out.extend_from_slice(&block[..first]);
    let mut rest = &block[first..];
    while !rest.is_empty() {
        let n = rest.len().min(MAX_FRAME);
        frame(out, n, CONTINUATION, if n == rest.len() { END_HEADERS } else { 0 }, b.stream);
        out.extend_from_slice(&rest[..n]);
        rest = &rest[n..];
    }
}

fn frame(out: &mut Vec<u8>, len: usize, kind: u8, flags: u8, stream: u32) {
    out.extend_from_slice(&(len as u32).to_be_bytes()[1..]);
    out.push(kind);
    out.push(flags);
    out.extend_from_slice(&stream.to_be_bytes());
}

impl<S: AsyncRead + Unpin> AsyncRead for Inbound<S> {
    fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        let me = self.get_mut();
        loop {
            if me.done < me.out.len() {
                let n = buf.remaining().min(me.out.len() - me.done);
                buf.put_slice(&me.out[me.done..me.done + n]);
                me.done += n;
                if me.done == me.out.len() {
                    me.out.clear();
                    me.done = 0;
                }
                return Poll::Ready(Ok(()));
            }
            if matches!(me.mode, Mode::Raw) && me.raw.is_empty() {
                return Pin::new(&mut me.inner).poll_read(cx, buf);
            }
            if me.eof {
                // A cut-off frame: pass it on as it is, then the end.
                me.mode = Mode::Raw;
                if me.raw.is_empty() {
                    return Poll::Ready(Ok(()));
                }
                me.process();
                continue;
            }
            let mut chunk = [0u8; 16 * 1024];
            let mut rb = ReadBuf::new(&mut chunk);
            match Pin::new(&mut me.inner).poll_read(cx, &mut rb) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                Poll::Ready(Ok(())) if rb.filled().is_empty() => me.eof = true,
                Poll::Ready(Ok(())) => {
                    me.raw.extend_from_slice(rb.filled());
                    me.process();
                }
            }
        }
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Inbound<S> {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().inner).poll_write(cx, buf)
    }
    fn poll_write_vectored(self: Pin<&mut Self>, cx: &mut Context<'_>, bufs: &[io::IoSlice<'_>]) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().inner).poll_write_vectored(cx, bufs)
    }
    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }
    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }
    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// The authority grpcio 1.85 sends for the target `unix:/var/folders/x/grpc.sock`.
    const GRPCIO: &str = "var%2Ffolders%2Fx%2Fgrpc.sock";

    /// A client's first bytes: the preface, empty SETTINGS, and two GET requests (streams 1 and 3) as a client's
    /// encoder writes them: the first with `authority` as a literal added to the dynamic table, the second naming
    /// that entry by its index (62), as grpcio does.
    fn requests(authority: &str) -> Vec<u8> {
        let mut b = PREFACE.to_vec();
        frame(&mut b, 0, 0x4, 0, 0);
        let mut first = vec![0x82, 0x86, 0x84]; // :method GET, :scheme http, :path /
        integer(&mut first, 1, 6, 0x40); // literal with incremental indexing, name :authority (static 1)
        integer(&mut first, authority.len(), 7, 0);
        first.extend_from_slice(authority.as_bytes());
        frame(&mut b, first.len(), HEADERS, END_HEADERS | END_STREAM, 1);
        b.extend_from_slice(&first);
        let second = [0x82, 0x86, 0x84, 0xbe]; // ..., :authority from the dynamic table (62)
        // Padded, with a priority, split over a CONTINUATION frame: all of it must survive the rewrite.
        let mut payload = vec![2u8]; // pad length
        payload.extend_from_slice(&[0, 0, 0, 0, 15]); // priority: depends on 0, weight 16
        payload.extend_from_slice(&second[..2]);
        payload.extend_from_slice(&[0, 0]);
        frame(&mut b, payload.len(), HEADERS, END_STREAM | PADDED | PRIORITY, 3);
        b.extend_from_slice(&payload);
        frame(&mut b, 2, CONTINUATION, END_HEADERS, 3);
        b.extend_from_slice(&second[2..]);
        b
    }

    /// Serve `client`'s bytes with hyper's HTTP/2 server (through [`Inbound`] when `adapt`): the authorities
    /// requests arrived with, and the frame types the server answered on streams 1 and 3.
    async fn serve(client: Vec<u8>, adapt: bool) -> (Vec<String>, Vec<u8>) {
        let (mut ours, theirs) = tokio::io::duplex(1 << 16);
        let seen = Arc::new(Mutex::new(Vec::new()));
        let s = seen.clone();
        let svc = hyper::service::service_fn(move |req: hyper::Request<hyper::body::Incoming>| {
            s.lock().unwrap().push(req.uri().authority().map(|a| a.to_string()).unwrap_or_default());
            async { Ok::<_, std::convert::Infallible>(hyper::Response::new(String::from("ok"))) }
        });
        let builder = hyper::server::conn::http2::Builder::new(hyper_util::rt::TokioExecutor::new());
        let server = tokio::spawn(async move {
            if adapt {
                let _ = builder.serve_connection(hyper_util::rt::TokioIo::new(Inbound::new(theirs)), svc).await;
            } else {
                let _ = builder.serve_connection(hyper_util::rt::TokioIo::new(theirs), svc).await;
            }
        });
        ours.write_all(&client).await.unwrap();
        // Read the server's frames until both streams ended (END_STREAM or RST_STREAM).
        let (mut got, mut ended, mut kinds) = (Vec::new(), 0, Vec::new());
        let read = async {
            while ended < 2 {
                let mut chunk = [0u8; 4096];
                let n = ours.read(&mut chunk).await.unwrap();
                assert!(n > 0, "the server closed the connection");
                got.extend_from_slice(&chunk[..n]);
                while let Some(h) = frame_header(&got).filter(|h| got.len() >= 9 + h.len) {
                    if h.stream == 1 || h.stream == 3 {
                        kinds.push(h.kind);
                        if h.kind == 0x3 || h.flags & END_STREAM != 0 {
                            ended += 1;
                        }
                    }
                    got.drain(..9 + h.len);
                }
            }
        };
        tokio::time::timeout(std::time::Duration::from_secs(10), read).await.expect("both streams answered");
        drop(ours);
        let _ = server.await;
        let seen = seen.lock().unwrap().clone();
        (seen, kinds)
    }

    #[tokio::test]
    async fn without_it_h2_resets_a_request_with_grpcios_authority() {
        let (seen, kinds) = serve(requests(GRPCIO), false).await;
        assert!(seen.is_empty());
        assert_eq!(kinds, [0x3, 0x3], "RST_STREAM on both streams");
    }

    #[tokio::test]
    async fn grpcios_authority_is_replaced_and_the_requests_answered() {
        let (seen, kinds) = serve(requests(GRPCIO), true).await;
        assert_eq!(seen, [REPLACEMENT, REPLACEMENT]);
        assert!(!kinds.contains(&0x3), "no RST_STREAM: {kinds:?}");
        assert_eq!(kinds.iter().filter(|&&k| k == 0x0).count(), 2, "a DATA frame per stream: {kinds:?}");
    }

    #[tokio::test]
    async fn a_valid_authority_passes_untouched() {
        let (seen, kinds) = serve(requests("localhost:50051"), true).await;
        assert_eq!(seen, ["localhost:50051", "localhost:50051"]);
        assert!(!kinds.contains(&0x3), "{kinds:?}");
    }

    /// `n` requests as Bun's HTTP/2 client sends a gRPC call: HEADERS, DATA with the message, an empty DATA that ends
    /// nothing, an empty DATA with END_STREAM. Served by hyper (through [`Inbound`] when `adapt`): how many were
    /// answered, and whether the server sent GOAWAY.
    async fn bun_calls(n: u32, adapt: bool) -> (usize, bool) {
        let mut b = PREFACE.to_vec();
        frame(&mut b, 0, 0x4, 0, 0);
        for i in 0..n {
            let stream = 2 * i + 1;
            let mut h = vec![0x83, 0x86, 0x84]; // :method POST, :scheme http, :path /
            integer(&mut h, 1, 4, 0); // literal without indexing, name :authority (static 1)
            integer(&mut h, 9, 7, 0);
            h.extend_from_slice(b"localhost");
            frame(&mut b, h.len(), HEADERS, END_HEADERS, stream);
            b.extend_from_slice(&h);
            frame(&mut b, 5, DATA, 0, stream);
            b.extend_from_slice(&[0, 0, 0, 0, 0]);
            frame(&mut b, 0, DATA, 0, stream);
            frame(&mut b, 0, DATA, END_STREAM, stream);
        }
        let (mut ours, theirs) = tokio::io::duplex(1 << 20);
        let svc = hyper::service::service_fn(|_req: hyper::Request<hyper::body::Incoming>| async { Ok::<_, std::convert::Infallible>(hyper::Response::new(String::from("ok"))) });
        let builder = hyper::server::conn::http2::Builder::new(hyper_util::rt::TokioExecutor::new());
        let server = tokio::spawn(async move {
            if adapt {
                let _ = builder.serve_connection(hyper_util::rt::TokioIo::new(Inbound::new(theirs)), svc).await;
            } else {
                let _ = builder.serve_connection(hyper_util::rt::TokioIo::new(theirs), svc).await;
            }
        });
        let (mut r, mut w) = tokio::io::split(ours);
        let writer = tokio::spawn(async move {
            let _ = w.write_all(&b).await;
            w
        });
        let (mut got, mut answered, mut goaway) = (Vec::new(), 0, false);
        let read = async {
            while answered < n as usize && !goaway {
                let mut chunk = [0u8; 8192];
                let k = r.read(&mut chunk).await.unwrap_or(0);
                if k == 0 {
                    break;
                }
                got.extend_from_slice(&chunk[..k]);
                while let Some(h) = frame_header(&got).filter(|h| got.len() >= 9 + h.len) {
                    goaway |= h.kind == 0x7;
                    if h.stream != 0 && h.flags & END_STREAM != 0 {
                        answered += 1;
                    }
                    got.drain(..9 + h.len);
                }
            }
        };
        tokio::time::timeout(std::time::Duration::from_secs(10), read).await.expect("answered or ended");
        let w = writer.await.unwrap();
        ours = r.unsplit(w);
        drop(ours);
        let _ = server.await;
        (answered, goaway)
    }

    #[tokio::test]
    async fn without_it_h2_ends_the_connection_of_buns_101st_call() {
        let (answered, goaway) = bun_calls(150, false).await;
        assert!(goaway, "GOAWAY (ENHANCE_YOUR_CALM, too_many_data_frames)");
        assert!(answered <= 100, "{answered}");
    }

    #[tokio::test]
    async fn buns_empty_data_frames_are_dropped_and_every_call_answered() {
        let (answered, goaway) = bun_calls(150, true).await;
        assert!(!goaway);
        assert_eq!(answered, 150);
    }

    #[test]
    fn only_empty_data_frames_that_end_nothing_are_dropped() {
        let h = |kind, len, flags| FrameHeader { len, kind, flags, stream: 1 };
        assert!(ends_nothing(&h(DATA, 0, 0)));
        assert!(!ends_nothing(&h(DATA, 0, END_STREAM)), "it ends the request");
        assert!(!ends_nothing(&h(DATA, 1, PADDED)), "padding counts in flow control");
        assert!(!ends_nothing(&h(DATA, 5, 0)));
        assert!(!ends_nothing(&h(HEADERS, 0, 0)));
    }

    #[test]
    fn a_large_block_is_split_into_continuation_frames() {
        let mut out = Vec::new();
        let block = vec![7u8; MAX_FRAME * 2 + 10];
        let b = Block { len: 0, stream: 5, end_stream: true, priority: Some([0, 0, 0, 0, 1]), fragment: Vec::new() };
        write_frames(&mut out, &b, &block);
        let mut at = 0;
        let mut frames = Vec::new();
        while let Some(h) = frame_header(&out[at..]) {
            assert!(h.len <= MAX_FRAME && h.stream == 5);
            frames.push((h.kind, h.flags, h.len));
            at += 9 + h.len;
        }
        assert_eq!(at, out.len());
        assert_eq!(frames, [(HEADERS, END_STREAM | PRIORITY, MAX_FRAME), (CONTINUATION, 0, MAX_FRAME), (CONTINUATION, END_HEADERS, 15)]);
    }
}
