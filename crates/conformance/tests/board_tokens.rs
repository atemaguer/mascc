//! The board: keys and tokens (spec/board.md §9.6), as `mascc board serve --key-init` writes the key files and
//! `mascc board token` mints. Every test skips while `mascc board serve` is not built (src/board.rs).
//!
//! What any minter must write is checked here on the bytes, without a signature library: the token's four parts, the
//! claims' fields in their order, the capability map simplified and in its order, the key files' forms and modes.
//! That the signatures verify, that the board accepts the tokens over TCP and that another minter's are accepted too
//! is checked where a signature library is at hand: mascc-identity's test vector (the one in §9.6), and the
//! TypeScript SDK's token tests (sdk/typescript/test/token.test.ts, token-live.test.ts).

use mascc_conformance::board::{skip, BoardServer, SERVE_ARGS};
use mascc_conformance::board_or_skip;
use serde_json::Value;
use std::os::unix::fs::PermissionsExt;

/// Base64url without padding (§9.6), strictly: None for anything else.
fn unb64(s: &str) -> Option<Vec<u8>> {
    let val = |c: u8| match c {
        b'A'..=b'Z' => Some(c - b'A'),
        b'a'..=b'z' => Some(c - b'a' + 26),
        b'0'..=b'9' => Some(c - b'0' + 52),
        b'-' => Some(62),
        b'_' => Some(63),
        _ => None,
    };
    if s.len() % 4 == 1 {
        return None;
    }
    let (mut out, mut acc, mut bits) = (Vec::new(), 0u32, 0);
    for c in s.bytes() {
        acc = (acc << 6) | u32::from(val(c)?);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    (acc == 0).then_some(out)
}

fn keys_of(v: &Value) -> Vec<&str> {
    v.as_object().expect("an object").keys().map(String::as_str).collect()
}

fn json_out(o: &std::process::Output) -> Value {
    serde_json::from_slice(&o.stdout).unwrap_or_else(|e| panic!("not JSON ({e}): {}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr)))
}

fn private_json(p: &std::path::Path) -> Value {
    let mode = std::fs::metadata(p).unwrap_or_else(|e| panic!("{}: {e}", p.display())).permissions().mode();
    assert_eq!(mode & 0o077, 0, "{} is private to its owner (§9.6): {mode:o}", p.display());
    serde_json::from_slice(&std::fs::read(p).unwrap()).unwrap()
}

/// §9.6: `--key-init` writes the project's key file and its public part in the keys file, in their forms; a token
/// `mascc board token` mints has the four parts, its claims the fields of the table in their order, its key the
/// project's, its lifetime the one asked for, its capability map the one asked for, simplified and in order.
#[test]
fn the_cli_mints_tokens_of_the_specs_form() {
    let b = board_or_skip!();
    let o = b.cli(&["board", "serve", "--project", &b.project, "--key-init"]);
    assert!(o.status.success(), "--key-init: {}", String::from_utf8_lossy(&o.stderr));
    let dir = b.home.join("boards").join(&b.project);

    let key = private_json(&dir.join("signing-key.json"));
    assert_eq!(keys_of(&key), ["id", "tenant", "scope", "seed"]);
    let id = key["id"].as_str().unwrap().to_string();
    assert!(id.len() == 16 && id.bytes().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()), "a generated key id is 16 lowercase hex digits: {id}");
    assert_eq!(key["tenant"], serde_json::json!({ "org": "local", "project": b.project }));
    assert_eq!(key["scope"], serde_json::json!({ "caps": { "*": "all" }, "max_ttl": 43200 }), "the project's key: everything, anyone, 12 hours");
    assert_eq!(unb64(key["seed"].as_str().unwrap()).map(|s| s.len()), Some(32), "the seed: 32 bytes, base64url");
    let records = private_json(&dir.join("keys.json"));
    let records = records.as_array().expect("the keys file is a list");
    assert_eq!(records.len(), 1);
    assert_eq!(keys_of(&records[0]), ["id", "tenant", "public", "scope"]);
    assert_eq!((&records[0]["id"], &records[0]["tenant"], &records[0]["scope"]), (&key["id"], &key["tenant"], &key["scope"]));
    assert_eq!(unb64(records[0]["public"].as_str().unwrap()).map(|s| s.len()), Some(32), "the public key: 32 bytes, base64url");
    // Again: the key is kept.
    assert!(b.cli(&["board", "serve", "--project", &b.project, "--key-init"]).status.success());
    assert_eq!(private_json(&dir.join("signing-key.json")), key);

    let o = b.cli(&["board", "token", "--project", &b.project, "bo", "--profile", "gx", "--caps", "dev/reviews=label; *=read; dev/=read,post", "--ttl", "600", "--json"]);
    assert!(o.status.success(), "board token: {}", String::from_utf8_lossy(&o.stderr));
    let out = json_out(&o);
    let token = out["token"].as_str().expect("the token");
    assert!(token.len() <= 4096);
    let parts: Vec<&str> = token.split('.').collect();
    assert_eq!(parts.len(), 4, "mascc1.<key id>.<claims>.<signature>: {token}");
    assert_eq!((parts[0], parts[1]), ("mascc1", id.as_str()), "signed by the project's key");
    assert_eq!(parts[3].len(), 86);
    assert_eq!(unb64(parts[3]).map(|s| s.len()), Some(64), "an Ed25519 signature, base64url");
    let claims: Value = serde_json::from_slice(&unb64(parts[2]).expect("the claims, base64url")).expect("the claims, JSON");
    assert_eq!(keys_of(&claims), ["v", "t", "sub", "prf", "iat", "exp", "cap", "jti"], "the fields in their order; no ext when it is empty");
    assert_eq!(claims["v"], 1);
    assert_eq!(claims["t"], key["tenant"]);
    assert_eq!((claims["sub"].as_str(), claims["prf"].as_str()), (Some("person:bo"), Some("gx")), "a bare name is a person");
    let (iat, exp) = (claims["iat"].as_u64().unwrap(), claims["exp"].as_u64().unwrap());
    assert_eq!(exp - iat, 600);
    assert_eq!(out["expiresAt"].as_u64(), Some(exp));
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    assert!(iat.abs_diff(now) < 60, "issued now: {iat} vs {now}");
    assert_eq!(claims["cap"].to_string(), r#"{"*":"read","dev/":"post","dev/reviews":"label"}"#, "simplified (dev/'s read is in *'s), * then subtrees then channels");
    assert_eq!(unb64(claims["jti"].as_str().unwrap()).map(|s| s.len()), Some(9), "the token's own id: 9 random bytes");

    let again = json_out(&b.cli(&["board", "token", "--project", &b.project, "service:ci", "--ttl", "60", "--json"]));
    let claims2: Value = serde_json::from_slice(&unb64(again["token"].as_str().unwrap().split('.').nth(2).unwrap()).unwrap()).unwrap();
    assert_eq!(keys_of(&claims2), ["v", "t", "sub", "iat", "exp", "cap", "jti"], "no prf for no profile");
    assert_eq!((claims2["sub"].as_str(), claims2["cap"].to_string()), (Some("service:ci"), r#"{"*":"all"}"#.to_string()), "no --caps: the key's");
    assert_ne!(claims2["jti"], claims["jti"]);
}

/// §9.6 minting: a lifetime over the key's `max_ttl` and a map that allows nothing are refused, and nothing is minted.
#[test]
fn the_cli_refuses_what_the_key_cannot_mint() {
    let b = board_or_skip!();
    assert!(b.cli(&["board", "serve", "--project", &b.project, "--key-init"]).status.success());
    for (args, reason) in [(&["--ttl", "43201"][..], "lifetime_too_long"), (&["--caps", ""][..], "no_capabilities")] {
        let mut a = vec!["board", "token", "--project", &b.project, "ada", "--json"];
        a.extend_from_slice(args);
        let o = b.cli(&a);
        assert_eq!(o.status.code(), Some(1), "{args:?}: {}", String::from_utf8_lossy(&o.stdout));
        let e = &json_out(&o)["error"];
        assert_eq!((e["code"].as_str(), e["reason"].as_str()), (Some("invalid"), Some(reason)), "{args:?}: {e}");
    }
    assert!(b.cli(&["board", "token", "--project", &b.project, "ada", "--ttl", "43200", "--json"]).status.success(), "the key's max_ttl itself is allowed");
}

/// §9.6: `--board` (repeatable) limits a token to those boards: its claims carry `brd`, after `cap`, the names by their
/// bytes; without it there is no `brd` (every board). A name that is not a board's is wrong usage.
#[test]
fn the_cli_mints_a_token_for_one_board() {
    let b = board_or_skip!();
    assert!(b.cli(&["board", "serve", "--project", &b.project, "--key-init"]).status.success());
    let o = b.cli(&["board", "token", "--project", &b.project, "bo", "--board", "wb-2", "--board", "wb-1", "--json"]);
    assert!(o.status.success(), "board token --board: {}", String::from_utf8_lossy(&o.stderr));
    let out = json_out(&o);
    assert_eq!(out["boards"], serde_json::json!(["wb-1", "wb-2"]));
    let claims: Value = serde_json::from_slice(&unb64(out["token"].as_str().unwrap().split('.').nth(2).unwrap()).unwrap()).unwrap();
    assert_eq!(keys_of(&claims), ["v", "t", "sub", "iat", "exp", "cap", "brd", "jti"], "brd after cap");
    assert_eq!(claims["brd"], serde_json::json!(["wb-1", "wb-2"]));
    let o = b.cli(&["board", "token", "--project", &b.project, "bo", "--board", "Not A Board", "--json"]);
    assert_eq!(o.status.code(), Some(2), "{}", String::from_utf8_lossy(&o.stdout));
}

/// A server of the test's project restarted with `--listen` on a free port and `more`, after `--key-init` and
/// `--tls-init`: the server, its address and its certificate. None (skipped) for a server of MASCC_TEST_BOARD_SERVE_ARGS.
fn over_tcp(b: BoardServer, more: &[&str]) -> Option<Tcp> {
    if std::env::var(SERVE_ARGS).is_ok_and(|a| !a.trim().is_empty()) {
        skip("a server of MASCC_TEST_BOARD_SERVE_ARGS: this test starts its own TCP listener");
        return None;
    }
    let project = b.project.clone();
    for init in ["--key-init", "--tls-init"] {
        let o = b.cli(&["board", "serve", "--project", &project, init]);
        assert!(o.status.success(), "{init}: {}", String::from_utf8_lossy(&o.stderr));
    }
    Some(Tcp::start(b, more))
}

struct Tcp {
    b: BoardServer,
    address: String,
    ca: String,
}

impl Tcp {
    fn start(b: BoardServer, more: &[&str]) -> Tcp {
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let address = format!("localhost:{port}");
        let mut args = vec!["--listen", &address];
        args.extend_from_slice(more);
        let b = b.restart_with(&args);
        let ca = b.home.join("boards").join(&b.project).join("tls").join("cert.pem").to_str().unwrap().to_string();
        Tcp { b, address, ca }
    }

    /// The same store, served again with `more`.
    fn restart(self, more: &[&str]) -> Tcp {
        Tcp::start(self.b, more)
    }

    /// `mascc board token <principal> <more> --json`: the token.
    fn mint(&self, principal: &str, more: &[&str]) -> String {
        let mut a = vec!["board", "token", "--project", &self.b.project, principal];
        a.extend_from_slice(more);
        a.push("--json");
        json_out(&self.b.cli(&a))["token"].as_str().expect("a token").to_string()
    }

    /// `mascc board <args> --json` over TCP with `token`: its exit code and output.
    fn call(&self, token: &str, args: &[&str]) -> (Option<i32>, Value) {
        let mut a = vec!["board"];
        a.extend_from_slice(args);
        a.extend_from_slice(&["--server", &self.address, "--token", token, "--ca", &self.ca, "--json"]);
        // The listener may take a moment after the socket answers.
        let until = std::time::Instant::now() + std::time::Duration::from_secs(20);
        loop {
            let o = self.b.cli(&a);
            let v = json_out(&o);
            if v["error"]["code"] != "unavailable" || std::time::Instant::now() > until {
                return (o.status.code(), v);
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    }

    /// `mascc board <args> --json` on the server's socket, as its OS user: the output, which must succeed.
    fn local(&self, args: &[&str]) -> Value {
        let mut a = vec!["board"];
        a.extend_from_slice(args);
        a.extend_from_slice(&["--project", &self.b.project, "--json"]);
        let o = self.b.cli(&a);
        assert_eq!(o.status.code(), Some(0), "mascc {a:?}: {}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
        json_out(&o)
    }
}

/// The error of a failed call: its code, reason and what decided.
fn refusal(r: &(Option<i32>, Value)) -> (Option<i32>, Option<&str>, Option<&str>, Option<&str>) {
    let e = &r.1["error"];
    (r.0, e["code"].as_str(), e["reason"].as_str(), e["decidedBy"].as_str())
}

const ALL: &str = "read,post,label,claim,assign,sync,manage";

/// §9.6, §10.3: over TCP, a token limited to a board opens that board and is refused on any other (`main` among them),
/// `forbidden` reason `board`, decided by the token, with a next step that names the way out; the refused `Open`
/// makes no board. A token with no limit opens any (with `manage`, which over TCP a stored grant gives, §9.3).
#[test]
fn a_token_for_one_board_is_refused_on_the_others() {
    let b = board_or_skip!();
    let Some(t) = over_tcp(b, &[]) else { return };
    let (one, every) = (t.mint("bo", &["--board", "wb-1"]), t.mint("bo", &[]));
    // Making a board needs manage (§2.1); over TCP only a stored grant gives it (§9.3).
    t.local(&["grants", "put", "bo", "*", ALL]);
    let open = |token: &str, board: Option<&str>| {
        let mut a = vec!["open"];
        if let Some(n) = board {
            a.extend_from_slice(&["--board", n]);
        }
        t.call(token, &a)
    };
    let (code, v) = open(&one, Some("wb-1"));
    assert_eq!((code, v["board"].as_str()), (Some(0), Some("wb-1")), "its own board: {v}");
    for other in [Some("main"), None, Some("wb-2")] {
        let (code, v) = open(&one, other);
        let e = &v["error"];
        assert_eq!(code, Some(1), "{other:?}: {v}");
        assert_eq!((e["code"].as_str(), e["reason"].as_str(), e["decidedBy"].as_str()), (Some("forbidden"), Some("board"), Some("token")), "{other:?}: {e}");
        assert!(e["message"].as_str().unwrap().contains("wb-1"), "names the token's boards: {e}");
        assert!(e["next"].as_str().unwrap().contains("--board"), "says how to get a token for this board: {e}");
    }
    let (code, v) = open(&every, Some("wb-2"));
    assert_eq!((code, v["board"].as_str()), (Some(0), Some("wb-2")), "a token for every board: {v}");
}

/// §9.3, §10.2: the implicit grant follows the listener. Over TCP a caller has no implicit grant (a hosted board's):
/// whatever its token allows, only the grants stored on the board allow it anything, and a refusal is decided by
/// `default`; the operator puts those grants over the socket, where the server's user keeps the local implicit grant
/// of every verb. `--tcp-implicit-grant` gives TCP callers the local one too.
#[test]
fn over_tcp_only_the_stored_grants_allow() {
    let b = board_or_skip!();
    let Some(t) = over_tcp(b, &[]) else { return };
    let bo = t.mint("bo", &[]);
    let (code, v) = t.call(&bo, &["open"]);
    assert_eq!((code, v["board"].as_str()), (Some(0), Some("main")), "Open needs no verb: {v}");
    let r = t.call(&bo, &["post", "dev/a", "hello"]);
    assert_eq!(refusal(&r), (Some(1), Some("forbidden"), Some("post"), Some("default")), "no grant over TCP: {}", r.1);
    let r = t.call(&bo, &["read", "dev/a"]);
    assert_eq!(refusal(&r).1, Some("forbidden"), "no read either: {}", r.1);
    let r = t.call(&bo, &["open", "--board", "wb-1"]);
    assert_eq!(refusal(&r).1, Some("not-found"), "no manage, so no board made: {}", r.1);

    // The operator, on the socket, keeps every verb and grants bo the channels under dev/.
    t.local(&["post", "ops/a", "on the socket"]);
    t.local(&["grants", "put", "bo", "dev/", "read,post"]);
    let (code, v) = t.call(&bo, &["post", "dev/a", "hello"]);
    assert_eq!(code, Some(0), "the stored grant allows it: {v}");
    let (code, v) = t.call(&bo, &["read", "dev/a"]);
    assert_eq!(code, Some(0), "{v}");
    let r = t.call(&bo, &["post", "ops/a", "hello"]);
    assert_eq!(refusal(&r), (Some(1), Some("forbidden"), Some("post"), Some("default")), "elsewhere still nothing: {}", r.1);
    let r = t.call(&bo, &["explain", "bo", "ops/a", "read"]);
    assert_eq!(refusal(&r).1, Some("forbidden"), "ExplainGrant needs read on the board as a whole: {}", r.1);
    let v = t.local(&["explain", "bo", "ops/a", "read"]);
    assert_eq!((v["allowed"].as_bool(), v["decidedBy"].as_str()), (Some(true), Some("default")), "on the socket the local implicit grant: {v}");

    // With --tcp-implicit-grant a TCP caller has the local implicit grant too.
    let t = t.restart(&["--tcp-implicit-grant"]);
    let (code, v) = t.call(&bo, &["post", "ops/a", "hello"]);
    assert_eq!(code, Some(0), "every verb on *: {v}");
    let (code, v) = t.call(&bo, &["open", "--board", "wb-1"]);
    assert_eq!((code, v["board"].as_str()), (Some(0), Some("wb-1")), "manage makes the board: {v}");
}

/// §10.2: `--tcp-implicit-grant` is for a server with `--listen`.
#[test]
fn the_tcp_implicit_grant_needs_a_listener() {
    let b = board_or_skip!();
    let o = b.cli(&["board", "serve", "--project", "other", "--tcp-implicit-grant"]);
    assert_eq!(o.status.code(), Some(2), "{}", String::from_utf8_lossy(&o.stderr));
}
