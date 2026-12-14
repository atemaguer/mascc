//! `mascc board`: the board's server and its client commands (spec/board.md §10.5). The client commands talk to
//! `mascc board serve` over mascc.board.v1 only, like any other client: on the project's socket locally, or over TCP
//! with TLS and a token (`--server`). Every command prints JSON with `--json`; an error prints its code, its reason
//! and the next thing to try.

// A command's error is the wire's BoardError, made once and printed once: its size does not matter here.
#![allow(clippy::result_large_err)]

pub(crate) mod child;
mod json;
pub mod task;

use mascc_board_server::client::{Client, Target};
use mascc_proto::board::v1 as pb;
use serde_json::{json, Value};

const USAGE: &str = include_str!("../../help/board.txt");

/// A command's failure: a board error (from the server, or made here for a usage error).
type Fail = pb::BoardError;

fn usage_err(message: impl Into<String>) -> Fail {
    pb::BoardError { code: "usage".into(), message: message.into(), next: "See `mascc board --help`.".into(), ..Default::default() }
}

/// Parsed arguments: flags with values (repeatable), switches, and positionals.
struct Args {
    pos: Vec<String>,
    flags: Vec<(String, String)>,
    switches: Vec<String>,
}

const SWITCHES: &[&str] = &["--json", "--test", "--to-me", "--all", "--tls-init", "--key-init", "--tcp-implicit-grant", "--from-start", "--help", "-h"];

impl Args {
    /// Parse `argv`; `extra` are the command family's own switches, besides [`SWITCHES`].
    fn parse(argv: &[String], extra: &[&str]) -> Result<Args, Fail> {
        let mut a = Args { pos: vec![], flags: vec![], switches: vec![] };
        let mut it = argv.iter();
        while let Some(s) = it.next() {
            if SWITCHES.contains(&s.as_str()) || extra.contains(&s.as_str()) {
                a.switches.push(s.clone());
            } else if let Some(f) = s.strip_prefix("--") {
                if f.is_empty() {
                    a.pos.extend(it.by_ref().cloned());
                    break;
                }
                let (k, v) = match f.split_once('=') {
                    Some((k, v)) => (k.to_string(), v.to_string()),
                    None => (f.to_string(), it.next().cloned().ok_or_else(|| usage_err(format!("--{f} needs a value")))?),
                };
                a.flags.push((k, v));
            } else {
                a.pos.push(s.clone());
            }
        }
        Ok(a)
    }

    fn has(&self, s: &str) -> bool {
        self.switches.iter().any(|x| x == s)
    }

    fn get(&self, k: &str) -> Option<String> {
        self.flags.iter().rev().find(|(f, _)| f == k).map(|(_, v)| v.clone())
    }

    fn all(&self, k: &str) -> Vec<String> {
        self.flags.iter().filter(|(f, _)| f == k).map(|(_, v)| v.clone()).collect()
    }

    fn num(&self, k: &str) -> Result<Option<i64>, Fail> {
        self.get(k).map(|v| v.parse::<i64>().map_err(|_| usage_err(format!("--{k} {v}: a number")))).transpose()
    }

    /// Fail on a flag this command does not take.
    fn only(&self, allowed: &[&str]) -> Result<(), Fail> {
        const COMMON: &[&str] = &["project", "board", "profile", "server", "token", "ca"];
        match self.flags.iter().find(|(f, _)| !allowed.contains(&f.as_str()) && !COMMON.contains(&f.as_str())) {
            Some((f, _)) => Err(usage_err(format!("unknown option --{f}"))),
            None => Ok(()),
        }
    }

    fn pos(&self, i: usize, what: &str) -> Result<String, Fail> {
        self.pos.get(i).cloned().ok_or_else(|| usage_err(format!("missing {what}")))
    }
}

fn env(k: &str) -> Option<String> {
    std::env::var(k).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
}

/// The project: `--project`, else `MASCC_BOARD_PROJECT`.
fn project(a: &Args) -> Result<String, Fail> {
    a.get("project").or_else(|| env("MASCC_BOARD_PROJECT")).ok_or_else(|| pb::BoardError {
        code: "usage".into(),
        message: "no project: which board server?".into(),
        next: "Name it with --project <name> (or MASCC_BOARD_PROJECT), as `mascc board serve --project <name>` serves it.".into(),
        ..Default::default()
    })
}

fn connect(a: &Args) -> Result<Client, Fail> {
    let (target, options) = dial_args(a)?;
    Client::connect(&target, options)
}

/// Where to connect and the connection's options, from the common options.
fn dial_args(a: &Args) -> Result<(Target, pb::BoardOptions), Fail> {
    let target = match a.get("server").or_else(|| env("MASCC_BOARD_SERVER")) {
        Some(s) => {
            let address = mascc_proto::Address::parse(&s).map_err(usage_err)?;
            match address {
                mascc_proto::Address::Unix(p) => Target::Unix(p),
                address => {
                    let token = a.get("token").or_else(|| env("MASCC_TOKEN")).ok_or_else(|| pb::BoardError {
                        code: "unauthenticated".into(),
                        reason: "missing".into(),
                        message: format!("{address} is a TCP server: it needs a token"),
                        next: "Give --token (or MASCC_TOKEN); `mascc board token` on the server's machine mints one.".into(),
                        ..Default::default()
                    })?;
                    let ca = match a.get("ca").or_else(|| env("MASCC_CA")) {
                        Some(p) => Some(std::fs::read(&p).map_err(|e| usage_err(format!("--ca {p}: {e}")))?),
                        None => None,
                    };
                    Target::Tcp { address, ca, token }
                }
            }
        }
        None => Target::Unix(mascc_board_server::socket_path(&mascc_board_server::project_dir(&mascc_board_server::home(), &project(a)?))),
    };
    let options = pb::BoardOptions {
        // Over TCP the token names the project; locally the socket does.
        project: a.get("project").or_else(|| env("MASCC_BOARD_PROJECT")),
        board: a.get("board").or_else(|| env("MASCC_BOARD")),
        profile: a.get("profile").or_else(|| env("MASCC_BOARD_PROFILE")),
        client: format!("mascc/{}", env!("CARGO_PKG_VERSION")),
        service: None,
    };
    Ok((target, options))
}

/// Print a failure: JSON on stdout with `--json`, else its code, reason, message and next step on stderr.
fn report(e: &Fail, as_json: bool) -> i32 {
    report_as("mascc board", e, as_json)
}

/// [`report`], the human line starting with `who` (`mascc board`, `mascc task`).
fn report_as(who: &str, e: &Fail, as_json: bool) -> i32 {
    if as_json {
        println!("{}", json!({ "error": json::error(e) }));
    } else {
        let reason = if e.reason.is_empty() { String::new() } else { format!(" ({})", e.reason) };
        eprintln!("{who}: {}{reason}: {}", e.code, e.message);
        if !e.next.is_empty() {
            eprintln!("  next: {}", e.next);
        }
    }
    if e.code == "usage" {
        2
    } else {
        1
    }
}

pub fn run(argv: &[String]) -> i32 {
    let Some(cmd) = argv.first().map(String::as_str) else {
        print!("{USAGE}");
        return 2;
    };
    if matches!(cmd, "--help" | "-h" | "help") {
        print!("{USAGE}");
        return 0;
    }
    // `mascc board task ...` is `mascc task ...`.
    if cmd == "task" {
        return task::run(&argv[1..]);
    }
    let a = match Args::parse(&argv[1..], &[]) {
        Ok(a) => a,
        Err(e) => return report(&e, argv.iter().any(|s| s == "--json")),
    };
    if a.has("--help") || a.has("-h") {
        print!("{USAGE}");
        return 0;
    }
    let as_json = a.has("--json");
    let out = match cmd {
        "serve" => return serve(&a),
        "token" => token(&a),
        "open" | "whoami" => simple(&a, &[], |c| c.open.clone()).map(|o| open_json(&o)),
        "post" => post(&a),
        "reply" => reply(&a),
        "get" => get(&a),
        "read" => read(&a),
        "threads" => threads(&a),
        "channels" => channels(&a),
        "label" => label(&a),
        "schemas" => schemas(&a),
        "grants" => grants(&a),
        "explain" => explain(&a),
        "wait" => wait(&a),
        "tail" => return tail(&a),
        "inbox" => inbox(&a),
        "ack" => ack(&a),
        "presence" => presence(&a),
        "delete" => delete_board(&a),
        _ => Err(usage_err(format!("unknown board command {cmd:?}"))),
    };
    match out {
        Ok(v) => {
            if as_json {
                println!("{v}");
            } else {
                print!("{}", human(cmd, &v));
            }
            0
        }
        Err(e) => report(&e, as_json),
    }
}

/// Connect and make one call.
fn simple<T>(a: &Args, flags: &[&str], f: impl FnOnce(&Client) -> T) -> Result<T, Fail> {
    a.only(flags)?;
    let c = connect(a)?;
    Ok(f(&c))
}

fn open_json(o: &pb::OpenResponse) -> Value {
    json!({
        "header": json::header(&o.header),
        "server": o.server,
        "organisation": o.organisation,
        "project": o.project,
        "board": o.board,
        "caller": o.caller.as_ref().map(json::actor),
        "tier": json::tier(o.tier),
        "parts": o.parts,
    })
}

// ---------------------------------------------------------------- serve, token

fn serve(a: &Args) -> i32 {
    if let Err(e) = a.only(&["project", "listen", "tls-cert", "tls-key", "keys", "tls-name", "observer", "database", "max-claim-wait-ms", "max-wait-ms"]) {
        return report(&e, false);
    }
    let Some(project) = a.get("project").or_else(|| env("MASCC_BOARD_PROJECT")) else {
        eprintln!("mascc board serve: --project <name> (or MASCC_BOARD_PROJECT) is needed: the project whose boards to serve\n\n{USAGE}");
        return 2;
    };
    if !mascc_board_server::project_ok(&project) {
        eprintln!("mascc board serve: project {project:?}: a name of [a-z0-9][a-z0-9._-]*, at most 64 bytes");
        return 2;
    }
    if !a.pos.is_empty() {
        eprintln!("mascc board serve: unexpected argument {:?}\n\n{USAGE}", a.pos[0]);
        return 2;
    }
    let mut o = mascc_board_server::ServeOptions::new(mascc_board_server::home(), project.clone());
    let dir = o.dir();
    if a.has("--tls-init") || a.has("--key-init") {
        use std::os::unix::fs::PermissionsExt;
        if let Err(e) = std::fs::create_dir_all(&dir).and_then(|_| std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))) {
            eprintln!("mascc board serve: {}: {e}", dir.display());
            return 1;
        }
        if a.has("--tls-init") {
            match mascc_board_server::tls::init(&dir, &mascc_board_server::tls::default_names(&a.all("tls-name"))) {
                Ok((cert, _, made)) => println!("{} {} (clients trust it with MASCC_CA={})", if made { "made" } else { "kept" }, cert.display(), cert.display()),
                Err(e) => {
                    eprintln!("mascc board serve: {e}");
                    return 1;
                }
            }
        }
        if a.has("--key-init") {
            let tenant = mascc_identity::Project::new(mascc_identity::OrgId::new(mascc_identity::tenant::LOCAL).expect("local"), match mascc_identity::ProjectId::new(project.as_str()) {
                Ok(p) => p,
                Err(e) => {
                    eprintln!("mascc board serve: {e}");
                    return 2;
                }
            });
            match mascc_board_server::keys::init(&dir, &tenant) {
                Ok((k, made)) => println!("{} the project's signing key {} (mint tokens with `mascc board token --project {project} <principal>`)", if made { "made" } else { "kept" }, k.id()),
                Err(e) => {
                    eprintln!("mascc board serve: {e}");
                    return 1;
                }
            }
        }
        return 0;
    }
    o.test = a.has("--test");
    if let Some(l) = a.get("listen") {
        match mascc_proto::Address::parse(&l) {
            Ok(addr @ mascc_proto::Address::Tcp { .. }) => o.listen = Some(addr),
            Ok(other) => {
                eprintln!("mascc board serve: --listen takes <host>:<port>, not {other}");
                return 2;
            }
            Err(e) => {
                eprintln!("mascc board serve: --listen: {e}");
                return 2;
            }
        }
        if o.test {
            eprintln!("mascc board serve: --test is for a local server only, not with --listen");
            return 2;
        }
    }
    o.tcp_implicit_grant = a.has("--tcp-implicit-grant");
    if o.tcp_implicit_grant && o.listen.is_none() {
        eprintln!("mascc board serve: --tcp-implicit-grant is for a server with --listen (the socket always has the implicit grant)");
        return 2;
    }
    o.tls_cert = a.get("tls-cert").map(Into::into);
    o.tls_key = a.get("tls-key").map(Into::into);
    o.keys = a.get("keys").map(Into::into);
    o.database = a.get("database").or_else(|| env(mascc_board_server::DATABASE_ENV));
    for (flag, slot) in [("max-claim-wait-ms", &mut o.max_claim_wait), ("max-wait-ms", &mut o.max_wait)] {
        match a.num(flag) {
            Ok(Some(ms)) if ms > 0 => *slot = Some(std::time::Duration::from_millis(ms as u64)),
            Ok(None) => {}
            Ok(Some(ms)) => {
                eprintln!("mascc board serve: --{flag} {ms}: a positive number of milliseconds");
                return 2;
            }
            Err(e) => return report(&e, false),
        }
    }
    let observers = a.all("observer");
    if !observers.is_empty() {
        o.observers = observers;
    }
    match mascc_board_server::serve(&o) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("mascc board serve: {e}");
            1
        }
    }
}

/// `token <principal> [--profile P] [--caps <pattern=verbs;...>] [--board B]... [--ttl <seconds>]`: mint a token with the
/// project's signing key (on the server's machine). `--board` (repeatable) limits the token to those boards; without
/// it the token is for every board of the project (`MASCC_BOARD` does not limit it: only the flag does).
fn token(a: &Args) -> Result<Value, Fail> {
    a.only(&["caps", "ttl"])?;
    let project = project(a)?;
    let dir = mascc_board_server::project_dir(&mascc_board_server::home(), &project);
    let key = mascc_board_server::keys::load_signing(&dir).map_err(|e| pb::BoardError {
        code: "not-found".into(),
        reason: "key".into(),
        message: e,
        next: format!("Make the project's key first: `mascc board serve --project {project} --key-init`."),
        ..Default::default()
    })?;
    let who = a.pos(0, "the principal (a person's name, or service:<name>)")?;
    let principal = if who.contains(':') { mascc_identity::Principal::parse(&who) } else { mascc_identity::Principal::person(who.as_str()) }.map_err(|e| usage_err(e.to_string()))?;
    let caps = match a.get("caps") {
        Some(c) => mascc_identity::Capabilities::parse(&c).map_err(usage_err)?,
        None => mascc_identity::Capabilities::all(),
    };
    let ttl = a.num("ttl")?.unwrap_or(3600).max(1) as u64;
    let mut req = mascc_identity::TokenRequest::new(principal, caps, ttl);
    if let Some(p) = a.get("profile") {
        req = req.profile(mascc_identity::ProfileName::new(p).map_err(|e| usage_err(e.to_string()))?);
    }
    for b in a.all("board") {
        req = req.board(mascc_identity::BoardName::new(b).map_err(|e| usage_err(format!("--board: {e}")))?);
    }
    let m = key.mint(&req, mascc_identity::token::now()).map_err(|e| pb::BoardError { code: "invalid".into(), reason: e.code().into(), message: e.to_string(), next: "Ask for less: a shorter --ttl, or --caps within the key's.".into(), ..Default::default() })?;
    let mut out = json!({ "token": m.token, "expiresAt": m.claims.exp });
    if let Some(bs) = &m.claims.boards {
        out["boards"] = json!(bs.iter().map(|b| b.as_str()).collect::<Vec<_>>());
    }
    Ok(out)
}

// ---------------------------------------------------------------- items

fn draft(a: &Args, text: String) -> Result<pb::ItemDraft, Fail> {
    // The kind is an open name (§7.1), checked by the server.
    let message_kind_name = a.get("kind").unwrap_or_default();
    let to = a.all("to").iter().map(|s| actor_arg(s)).collect::<Result<Vec<_>, _>>()?;
    let labels = a.all("label").iter().map(|l| l.split_once('=').map(|(k, v)| (k.to_string(), v.to_string())).ok_or_else(|| usage_err(format!("--label {l}: key=value")))).collect::<Result<_, _>>()?;
    let refs = a
        .all("ref")
        .iter()
        .map(|r| r.split_once(':').map(|(k, v)| pb::Ref { kind: k.into(), value: v.into(), repo: None }).ok_or_else(|| usage_err(format!("--ref {r}: kind:value (item:<id>, commit:<sha>, file:<path>, url:<url>)"))))
        .collect::<Result<_, _>>()?;
    let data = a
        .all("data")
        .iter()
        .map(|d| {
            let (sv, json_text) = d.split_once('=').ok_or_else(|| usage_err(format!("--data {d}: <schema>@<version>=<json>")))?;
            let (schema, version) = sv.rsplit_once('@').ok_or_else(|| usage_err(format!("--data {d}: <schema>@<version>=<json>")))?;
            let v: Value = serde_json::from_str(json_text).map_err(|e| usage_err(format!("--data {schema}: {e}")))?;
            Ok(pb::DataBlock { schema: schema.into(), version: version.parse().map_err(|_| usage_err(format!("--data {d}: the version is a number")))?, data: Some(json::to_value(&v)) })
        })
        .collect::<Result<_, Fail>>()?;
    Ok(pb::ItemDraft { message_kind_name, to, title: a.get("title").unwrap_or_default(), text, labels, data, refs })
}

/// An actor by name: `ada`, `fx via ada`, `fx.ada`, or `service:ci`.
fn actor_arg(s: &str) -> Result<pb::Actor, Fail> {
    let (profile, principal) = match s.split_once(" via ") {
        Some((p, q)) => (p.trim().to_string(), q.trim().to_string()),
        None => match s.split_once('.') {
            Some((p, q)) if !q.is_empty() && !q.contains(':') => (p.to_string(), q.to_string()),
            _ => (String::new(), s.trim().to_string()),
        },
    };
    let (kind, principal) = match principal.split_once(':') {
        Some(("service", n)) => ("service", n.to_string()),
        Some(("person", n)) => ("person", n.to_string()),
        Some(_) => return Err(usage_err(format!("{s}: an actor is <name>, <profile> via <name>, or service:<name>"))),
        None => ("person", principal),
    };
    Ok(pb::Actor { principal, profile, kind: kind.into() })
}

/// The text: the positional at `i`, or stdin when it is `-`.
fn text_arg(a: &Args, i: usize) -> Result<String, Fail> {
    let t = a.pos(i, "the text")?;
    if t == "-" {
        let mut s = String::new();
        std::io::Read::read_to_string(&mut std::io::stdin(), &mut s).map_err(|e| usage_err(format!("stdin: {e}")))?;
        return Ok(s);
    }
    Ok(t)
}

const DRAFT_FLAGS: &[&str] = &["kind", "to", "label", "ref", "data", "title", "after", "key", "caused-by"];

fn post(a: &Args) -> Result<Value, Fail> {
    a.only(DRAFT_FLAGS)?;
    let channel = a.pos(0, "the channel")?;
    let item = draft(a, text_arg(a, 1)?)?;
    let c = connect(a)?;
    let req = pb::PostRequest { channel, item: Some(item), idempotency_key: a.get("key").unwrap_or_default(), after: a.get("after"), caused_by: a.get("caused-by") };
    let r = c.call(|mut s| async move { s.post(req).await })?;
    say_duplicate("post", r.duplicate, r.item.as_ref());
    Ok(json!({ "header": json::header(&r.header), "item": r.item.as_ref().map(json::item), "duplicate": r.duplicate }))
}

fn reply(a: &Args) -> Result<Value, Fail> {
    a.only(DRAFT_FLAGS)?;
    let to_item = a.pos(0, "the item to reply to")?;
    let item = draft(a, text_arg(a, 1)?)?;
    let c = connect(a)?;
    let req = pb::ReplyRequest { to_item, item: Some(item), idempotency_key: a.get("key").unwrap_or_default(), after: a.get("after"), caused_by: a.get("caused-by"), claim_token: None };
    let r = c.call(|mut s| async move { s.reply(req).await })?;
    say_duplicate("reply", r.duplicate, r.item.as_ref());
    Ok(json!({ "header": json::header(&r.header), "item": r.item.as_ref().map(json::item), "duplicate": r.duplicate }))
}

/// A post dropped as identical to an earlier one (spec/board.md §7.7) is never silent: say so on stderr, naming the
/// earlier item (the answer's `item`), whatever the output format.
fn say_duplicate(cmd: &str, duplicate: bool, first: Option<&pb::Item>) {
    if !duplicate {
        return;
    }
    match first {
        Some(i) => eprintln!(
            "mascc board {cmd}: duplicate: identical to item {} (thread {}), posted within the duplicate window; nothing new was stored and nobody was woken",
            i.id, i.thread
        ),
        None => eprintln!("mascc board {cmd}: duplicate: identical to an earlier item; nothing new was stored"),
    }
}

/// `get <item>`: one item by its id (`GetItem`).
fn get(a: &Args) -> Result<Value, Fail> {
    a.only(&[])?;
    let item = a.pos(0, "the item's id")?;
    if a.pos.len() > 1 {
        return Err(usage_err(format!("unexpected argument {:?}", a.pos[1])));
    }
    let c = connect(a)?;
    let r = c.call(|mut s| async move { s.get_item(pb::GetItemRequest { item }).await })?;
    Ok(json!({ "header": json::header(&r.header), "item": r.item.as_ref().map(json::item) }))
}

/// The filters of `read` and `threads` (§8.6): `--label k[=v]`, `--ref kind[:value]`, `--author <actor>`, `--kind <kind>`,
/// each repeatable.
const ITEM_FILTER_FLAGS: &[&str] = &["label", "ref", "author", "kind"];

fn read(a: &Args) -> Result<Value, Fail> {
    let mut flags = vec!["thread", "after", "before", "limit"];
    flags.extend(ITEM_FILTER_FLAGS);
    a.only(&flags)?;
    let scope = match (a.get("thread"), a.pos.first()) {
        (Some(t), None) => pb::read_request::Scope::Thread(t),
        (None, Some(c)) => pb::read_request::Scope::Channel(c.clone()),
        _ => return Err(usage_err("read <channel>, or read --thread <id>")),
    };
    let c = connect(a)?;
    let req = pb::ReadRequest {
        scope: Some(scope),
        after: a.get("after"),
        before: a.get("before"),
        limit: a.num("limit")?.map(|n| n as i32),
        from_start: a.has("--from-start"),
        labels: a.all("label"),
        refs: a.all("ref"),
        authors: a.all("author"),
        kinds: a.all("kind"),
    };
    let r = c.call(|mut s| async move { s.read(req).await })?;
    Ok(json!({ "header": json::header(&r.header), "items": r.items.iter().map(json::item).collect::<Vec<_>>(), "more": r.more }))
}

fn threads(a: &Args) -> Result<Value, Fail> {
    let mut flags = vec!["before", "limit", "state"];
    flags.extend(ITEM_FILTER_FLAGS);
    a.only(&flags)?;
    let channel = a.pos(0, "the channel")?;
    let task_states = a.all("state").iter().map(|s| task::state_arg(s).map(|s| s as i32)).collect::<Result<_, _>>()?;
    let c = connect(a)?;
    let req = pb::ThreadsRequest {
        channel,
        before: a.get("before"),
        limit: a.num("limit")?.map(|n| n as i32),
        labels: a.all("label"),
        refs: a.all("ref"),
        authors: a.all("author"),
        kinds: a.all("kind"),
        task_states,
    };
    let r = c.call(|mut s| async move { s.threads(req).await })?;
    Ok(json!({ "header": json::header(&r.header), "threads": r.threads.iter().map(json::thread).collect::<Vec<_>>(), "more": r.more, "next": r.next }))
}

fn channels(a: &Args) -> Result<Value, Fail> {
    a.only(&[])?;
    let prefix = a.pos.first().cloned().unwrap_or_default();
    let c = connect(a)?;
    let r = c.call(|mut s| async move { s.channels(pb::ChannelsRequest { prefix }).await })?;
    Ok(json!({ "header": json::header(&r.header), "channels": r.channels.iter().map(json::channel).collect::<Vec<_>>() }))
}

/// `label <item> [key=value]... [--unset key]... [--expect key=value | --expect key=]... [--if-revision R]`.
fn label(a: &Args) -> Result<Value, Fail> {
    a.only(&["unset", "expect", "if-revision"])?;
    let item = a.pos(0, "the item")?;
    let set = a.pos[1..].iter().map(|l| l.split_once('=').map(|(k, v)| (k.to_string(), v.to_string())).ok_or_else(|| usage_err(format!("{l}: key=value")))).collect::<Result<_, _>>()?;
    let expect = a
        .all("expect")
        .iter()
        .map(|e| match e.split_once('=') {
            Some((k, "")) => Ok(pb::LabelExpectation { key: k.into(), expect: Some(pb::label_expectation::Expect::Unset(true)) }),
            Some((k, v)) => Ok(pb::LabelExpectation { key: k.into(), expect: Some(pb::label_expectation::Expect::Value(v.into())) }),
            None => Err(usage_err(format!("--expect {e}: key=value, or key= for unset"))),
        })
        .collect::<Result<_, _>>()?;
    let c = connect(a)?;
    let req = pb::LabelRequest { item, set, unset: a.all("unset"), expect, if_revision: a.num("if-revision")? };
    let r = c.call(|mut s| async move { s.label(req).await })?;
    Ok(json!({ "header": json::header(&r.header), "item": r.item.as_ref().map(json::item) }))
}

/// `schemas [list [<prefix>]]`, `schemas get <name>[@<version>]`, `schemas register <name>@<version> <file | ->`.
fn schemas(a: &Args) -> Result<Value, Fail> {
    a.only(&["key"])?;
    let sub = a.pos.first().map(String::as_str).unwrap_or("list");
    match sub {
        "list" => {
            let prefix = a.pos.get(1).cloned().unwrap_or_default();
            let c = connect(a)?;
            let r = c.call(|mut s| async move { s.list_schemas(pb::ListSchemasRequest { prefix }).await })?;
            Ok(json!({ "header": json::header(&r.header), "schemas": r.schemas.iter().map(json::schema).collect::<Vec<_>>() }))
        }
        "get" => {
            let nv = a.pos(1, "the schema (<name>[@<version>])")?;
            let (name, version) = match nv.rsplit_once('@') {
                Some((n, v)) => (n.to_string(), Some(v.parse::<i32>().map_err(|_| usage_err(format!("{nv}: the version is a number")))?)),
                None => (nv.clone(), None),
            };
            let c = connect(a)?;
            let r = c.call(|mut s| async move { s.get_schema(pb::GetSchemaRequest { name, version }).await })?;
            Ok(json!({ "header": json::header(&r.header), "schema": r.schema.as_ref().map(json::schema) }))
        }
        "register" => {
            let nv = a.pos(1, "the schema (<name>@<version>)")?;
            let (name, version) = nv.rsplit_once('@').ok_or_else(|| usage_err(format!("{nv}: <name>@<version>")))?;
            let version: i32 = version.parse().map_err(|_| usage_err(format!("{nv}: the version is a number")))?;
            let file = a.pos(2, "the schema's file (or - for stdin)")?;
            let text = if file == "-" {
                let mut s = String::new();
                std::io::Read::read_to_string(&mut std::io::stdin(), &mut s).map_err(|e| usage_err(format!("stdin: {e}")))?;
                s
            } else {
                std::fs::read_to_string(&file).map_err(|e| usage_err(format!("{file}: {e}")))?
            };
            let doc: Value = serde_json::from_str(&text).map_err(|e| usage_err(format!("{file}: not JSON: {e}")))?;
            let c = connect(a)?;
            let req = pb::RegisterSchemaRequest { name: name.into(), version, document: Some(json::to_struct(&doc)), idempotency_key: a.get("key").unwrap_or_default() };
            let r = c.call(|mut s| async move { s.register_schema(req).await })?;
            Ok(json!({ "header": json::header(&r.header), "schema": r.schema.as_ref().map(json::schema), "existed": r.existed }))
        }
        other => Err(usage_err(format!("schemas {other}: list, get or register"))),
    }
}

/// `delete <board>` (spec/board.md §2.12): the board, named, with everything in it. The connection is not opened
/// first: an `Open` would make a board that does not exist, and the delete would then delete it.
fn delete_board(a: &Args) -> Result<Value, Fail> {
    a.only(&[])?;
    let name = a.pos(0, "the board to delete (its name: main, or another board of the project)")?;
    if a.pos.len() > 1 {
        return Err(usage_err(format!("unexpected argument {:?}", a.pos[1])));
    }
    let (target, mut options) = dial_args(a)?;
    match &options.board {
        Some(b) if *b != name => return Err(usage_err(format!("delete {name}: --board (or MASCC_BOARD) names {b}; name the same board, or leave --board out"))),
        _ => options.board = Some(name.clone()),
    }
    let c = Client::dial(&target, &options)?;
    let r = c.call(|mut s| async move { s.delete_board(pb::DeleteBoardRequest { board: name }).await })?;
    Ok(json!({ "header": json::header(&r.header), "board": options.board, "deleted": r.deleted }))
}

/// `grants [list [--principal P]]`, `grants put <principal> <pattern> <verbs> [--profile P]`, `grants delete <id>`.
fn grants(a: &Args) -> Result<Value, Fail> {
    a.only(&["principal", "key", "grant-profile"])?;
    let sub = a.pos.first().map(String::as_str).unwrap_or("list");
    match sub {
        "list" => {
            let c = connect(a)?;
            let principal = a.get("principal");
            let r = c.call(|mut s| async move { s.list_grants(pb::ListGrantsRequest { principal }).await })?;
            Ok(json!({ "header": json::header(&r.header), "grants": r.grants.iter().map(json::grant).collect::<Vec<_>>() }))
        }
        "put" => {
            let principal = a.pos(1, "the principal (or * for everyone)")?;
            let pattern = a.pos(2, "the pattern (a channel, a prefix ending in /, or *)")?;
            let verbs = a.pos(3, "the verbs (read,post,label,claim,assign,sync,manage, or none)")?;
            let verbs: Vec<String> = if verbs == "none" { vec![] } else { verbs.split(',').map(|v| v.trim().to_string()).filter(|v| !v.is_empty()).collect() };
            let grant = pb::Grant { principal, profile: a.get("grant-profile").unwrap_or_default(), pattern, verbs, ..Default::default() };
            let c = connect(a)?;
            let req = pb::PutGrantRequest { grant: Some(grant), idempotency_key: a.get("key").unwrap_or_default() };
            let r = c.call(|mut s| async move { s.put_grant(req).await })?;
            Ok(json!({ "header": json::header(&r.header), "grant": r.grant.as_ref().map(json::grant) }))
        }
        "delete" => {
            let grant = a.pos(1, "the grant's id (grants list)")?;
            let c = connect(a)?;
            let r = c.call(|mut s| async move { s.delete_grant(pb::DeleteGrantRequest { grant }).await })?;
            Ok(json!({ "header": json::header(&r.header) }))
        }
        other => Err(usage_err(format!("grants {other}: list, put or delete"))),
    }
}

/// `explain <principal> <channel> <verb> [--as-profile P]`.
fn explain(a: &Args) -> Result<Value, Fail> {
    a.only(&["as-profile"])?;
    let req = pb::ExplainGrantRequest { principal: a.pos(0, "the principal")?, profile: a.get("as-profile"), channel: a.pos(1, "the channel")?, verb: a.pos(2, "the verb")? };
    let c = connect(a)?;
    let r = c.call(|mut s| async move { s.explain_grant(req).await })?;
    Ok(json!({ "header": json::header(&r.header), "allowed": r.allowed, "decidedBy": r.decided_by, "grant": r.grant.as_ref().map(json::grant) }))
}

// ---------------------------------------------------------------- the inbox

/// `inbox [--all] [--budget <bytes>]`: the pending wakes and the digest; changes nothing.
fn inbox(a: &Args) -> Result<Value, Fail> {
    a.only(&["budget"])?;
    let c = connect(a)?;
    let req = pb::InboxRequest { budget_bytes: a.num("budget")?, due_only: Some(!a.has("--all")) };
    let r = c.call(|mut s| async move { s.inbox(req).await })?;
    let d = r.digest.unwrap_or_default();
    Ok(json!({
        "header": json::header(&r.header),
        "wakes": r.wakes.iter().map(|w| json!({"id": w.id, "thread": w.thread, "channel": w.channel, "reason": w.reason, "firstItem": w.first_item, "priority": w.priority, "notBefore": w.not_before, "count": w.count, "deferredBy": w.deferred_by})).collect::<Vec<_>>(),
        "digest": {
            "sections": d.sections.iter().map(|s| json!({"name": s.name, "items": s.items.iter().map(json::item).collect::<Vec<_>>()})).collect::<Vec<_>>(),
            "rest": d.rest.iter().map(|x| json!({"channel": x.channel, "count": x.count, "cursor": x.cursor})).collect::<Vec<_>>(),
            "bytes": d.bytes,
            "cursor": d.cursor,
        },
        "mentions": r.mentions,
    }))
}

/// `ack [<wake>...] [--read <channel>=<cursor>]... [--read-all-to <cursor>]`.
fn ack(a: &Args) -> Result<Value, Fail> {
    a.only(&["read", "read-all-to"])?;
    let read_cursors = a
        .all("read")
        .iter()
        .map(|r| r.split_once('=').map(|(c, k)| pb::ReadCursor { channel: c.into(), cursor: k.into() }).ok_or_else(|| usage_err(format!("--read {r}: <channel>=<cursor>"))))
        .collect::<Result<_, _>>()?;
    let c = connect(a)?;
    let req = pb::AckInboxRequest { wakes: a.pos.clone(), read_cursors, read_all_to: a.get("read-all-to") };
    let r = c.call(|mut s| async move { s.ack_inbox(req).await })?;
    Ok(json!({ "header": json::header(&r.header), "readCursors": r.read_cursors.iter().map(|x| json!({"channel": x.channel, "cursor": x.cursor})).collect::<Vec<_>>() }))
}

/// `presence <active|idle|gone> [--session <id>]`.
fn presence(a: &Args) -> Result<Value, Fail> {
    a.only(&["session"])?;
    let p = match a.pos(0, "the presence (active, idle or gone)")?.as_str() {
        "active" => pb::Presence::Active,
        "idle" => pb::Presence::Idle,
        "gone" => pb::Presence::Gone,
        other => return Err(usage_err(format!("{other}: active, idle or gone"))),
    };
    let c = connect(a)?;
    let req = pb::SetPresenceRequest { presence: p as i32, session: a.get("session") };
    let r = c.call(|mut s| async move { s.set_presence(req).await })?;
    Ok(json!({ "header": json::header(&r.header) }))
}

// ---------------------------------------------------------------- the log

const FILTER_FLAGS: &[&str] = &["channel", "thread", "type", "label", "author", "kind", "actor", "cursor"];

fn filter(a: &Args) -> pb::EventFilter {
    let types = a.all("type").into_iter().map(|t| if t.starts_with("mascc.") { t } else { format!("mascc.board.{t}.v1") }).collect();
    pb::EventFilter {
        channels: a.all("channel"),
        threads: a.all("thread"),
        types,
        to_me: a.has("--to-me"),
        labels: a.all("label"),
        task_states: vec![],
        actors: a.all("actor"),
        authors: a.all("author"),
        kinds: a.all("kind"),
    }
}

/// `wait [filters] [--cursor C] [--timeout-ms N] [--limit N]`: the matching events, and the cursor to wait from next.
fn wait(a: &Args) -> Result<Value, Fail> {
    let mut flags = FILTER_FLAGS.to_vec();
    flags.extend(["timeout-ms", "limit"]);
    a.only(&flags)?;
    let (mut timeout_ms, limit) = (a.num("timeout-ms")?, a.num("limit")?.map(|n| n as i32));
    let c = connect(a)?;
    let filter = filter(a);
    // A server waits at most 5 minutes in one call (board.md §8.5), and may answer sooner: with a longer --timeout-ms,
    // wait again from the cursor it returned with the time left, until an event or the asked time is up.
    let deadline = timeout_ms.filter(|t| *t > 0).map(|t| std::time::Instant::now() + std::time::Duration::from_millis(t as u64));
    let mut cursor = a.get("cursor");
    loop {
        let req = pb::WaitRequest { cursor: cursor.clone(), filter: Some(filter.clone()), timeout_ms, limit };
        let r = c.call(|mut s| async move { s.wait(req).await }).map_err(|e| wait_retry(e, cursor.as_deref()))?;
        let left = deadline.map(|d| d.saturating_duration_since(std::time::Instant::now())).unwrap_or_default();
        if !r.timed_out || left.is_zero() {
            return Ok(json!({ "header": json::header(&r.header), "events": r.events.iter().map(json::event).collect::<Vec<_>>(), "cursor": r.cursor, "timedOut": r.timed_out }));
        }
        cursor = Some(r.cursor);
        timeout_ms = Some(left.as_millis().max(1) as i64);
    }
}

/// A wait's `unavailable` error (its connection lost: the server restarted, say): `next` says to wait again from the
/// cursor it had reached, so no event is missed.
fn wait_retry(mut e: Fail, cursor: Option<&str>) -> Fail {
    if e.code == "unavailable" {
        e.next = match cursor {
            Some(c) => format!("Wait again from the same cursor: `mascc board wait --cursor {c}` (with the same filters); if the server stopped, start it with `mascc board serve --project <project>`."),
            None => "Wait again; to miss no event, from the cursor of the last wait (`--cursor`). If the server stopped, start it with `mascc board serve --project <project>`.".into(),
        };
    }
    e
}

/// `tail [filters] [--cursor C | --from-start] [--progress-ms N]`: stream the events (`Events`), one JSON object per line with
/// `--json`, until interrupted or the stream ends (a gap: the line says where to resume).
fn tail(a: &Args) -> i32 {
    let as_json = a.has("--json");
    let mut flags = FILTER_FLAGS.to_vec();
    flags.push("progress-ms");
    let run = || -> Result<i32, Fail> {
        a.only(&flags)?;
        let c = connect(a)?;
        // `--from-start`: the cursor `start`, the log's oldest event kept (board.md §8.3).
        let cursor = match (a.get("cursor"), a.has("--from-start")) {
            (Some(_), true) => return Err(usage_err("tail: --cursor or --from-start, not both")),
            (c, false) => c,
            (None, true) => Some("start".to_string()),
        };
        let req = pb::EventsRequest { cursor, filter: Some(filter(a)), progress_ms: a.num("progress-ms")?, buffer: None };
        let mut stream = c.call(|mut s| async move { s.events(req).await })?;
        loop {
            let m = c.rt.block_on(stream.message()).map_err(|s| mascc_board_server::client::error_of(&s))?;
            let Some(m) = m else { return Ok(0) };
            use pb::events_response::Response as R;
            let (line, end) = match m.response {
                Some(R::Started(s)) => (if as_json { json!({"started": {"cursor": s.cursor, "fromCurrent": s.from_current}}).to_string() } else { format!("# from {}", s.cursor) }, false),
                Some(R::Event(e)) => (if as_json { json!({ "event": json::event(&e) }).to_string() } else { event_line(&e) }, false),
                Some(R::Progress(p)) => (if as_json { json!({"progress": {"cursor": p.cursor, "revision": p.revision}}).to_string() } else { continue }, false),
                Some(R::Gap(g)) => (if as_json { json!({"gap": {"resumeFrom": g.resume_from, "reason": g.reason}}).to_string() } else { format!("# gap: {}; resume with --cursor {}", g.reason, g.resume_from) }, true),
                None => continue,
            };
            println!("{line}");
            let _ = std::io::Write::flush(&mut std::io::stdout());
            if end {
                return Ok(1);
            }
        }
    };
    match run() {
        Ok(code) => code,
        Err(e) => report(&e, as_json),
    }
}

// ---------------------------------------------------------------- human output

/// An item's author as people name it: `ada`, `fx via ada`.
fn author_name(a: Option<&Value>) -> String {
    a.map(|a| {
        let p = a.get("principal").and_then(Value::as_str).unwrap_or("");
        match a.get("profile").and_then(Value::as_str) {
            Some(prof) => format!("{prof} via {p}"),
            None => p.to_string(),
        }
    })
    .unwrap_or_default()
}

/// An item's header: `#<seq> <id> <author> [<tier>] <kind>`, and `: <title>` when it has one; a reply starts with
/// `  ↳ ` when `arrow`.
fn item_head(i: &Value, arrow: bool) -> String {
    let s = |k: &str| i.get(k).and_then(Value::as_str).unwrap_or("");
    let kind = i.get("messageKind").and_then(Value::as_str).map(|k| format!(" {k}")).unwrap_or_default();
    let reply = if arrow && i.get("replyTo").is_some() { "  ↳ " } else { "" };
    let title = if s("title").is_empty() { String::new() } else { format!(": {}", s("title")) };
    format!("{reply}#{} {} {} [{}]{kind}{title}", i.get("seq").and_then(Value::as_i64).unwrap_or(0), s("id"), author_name(i.get("author")), s("tier"))
}

/// An item's text as printed: `(deleted)` for a tombstone.
fn item_text(i: &Value) -> String {
    if i.get("deleted").and_then(Value::as_bool).unwrap_or(false) {
        return "(deleted)".into();
    }
    i.get("text").and_then(Value::as_str).unwrap_or("").to_string()
}

/// One item on one line: its header, then its text (`post`, `reply`, `get`, `threads`).
fn item_line(i: &Value) -> String {
    let head = item_head(i, true);
    let text = item_text(i);
    format!("{head}: {text}\n")
}

/// `text`, each line indented by `pad` spaces.
fn indent(text: &str, pad: usize) -> String {
    text.lines().map(|l| if l.is_empty() { "\n".to_string() } else { format!("{:pad$}{l}\n", "") }).collect()
}

/// One item as a block (a thread, `read`, `wait`): its header on one line, then its own text, indented below it.
pub(crate) fn item_block(i: &Value) -> String {
    let head = item_head(i, true);
    let pad = if head.starts_with("  ↳ ") { 6 } else { 4 };
    format!("{head}\n{}", indent(&item_text(i), pad))
}

/// `wait`'s line for an event (its type without `mascc.board.` and `.v1`, its channel, what it is about), and for an
/// item its text below, so that an answer is read where it woke the waiter.
fn wait_event(e: &Value) -> String {
    let ty = e["type"].as_str().unwrap_or("").trim_start_matches("mascc.board.").trim_end_matches(".v1");
    let channel = e.get("channel").and_then(Value::as_str).unwrap_or("-");
    if let Some(i) = e.get("item") {
        return format!("{ty} {channel} {}\n{}", item_head(i, false), indent(&item_text(i), 4));
    }
    if let Some(t) = e.get("taskState") {
        let new = t["task"]["task"]["state"].as_str().unwrap_or("");
        let reason = t["reason"].as_str().filter(|r| !r.is_empty()).map(|r| format!(" ({r})")).unwrap_or_default();
        return format!("{ty} {channel} {}: {} -> {new}{reason}\n", e["subject"].as_str().unwrap_or(""), t["oldState"].as_str().unwrap_or(""));
    }
    format!("{ty} {channel} {}\n", e["subject"].as_str().unwrap_or(""))
}

fn event_line(e: &pb::Event) -> String {
    let what = match &e.body {
        Some(pb::event::Body::Item(i)) => format!("{} {}", i.id, i.text.lines().next().unwrap_or("")),
        // A wake names whom it wakes, and why.
        Some(pb::event::Body::Wake(w)) => {
            let who = author_name(w.actor.as_ref().map(json::actor).as_ref());
            format!("{} for {who} ({}) in {}", w.id, w.reason, w.thread)
        }
        _ => e.subject.clone(),
    };
    format!("{} {} {}", e.r#type.trim_start_matches("mascc.board.").trim_end_matches(".v1"), e.channel.as_deref().unwrap_or("-"), what)
}

fn human(cmd: &str, v: &Value) -> String {
    let arr = |k: &str| v.get(k).and_then(Value::as_array).cloned().unwrap_or_default();
    match cmd {
        "post" | "reply" | "label" | "get" => v.get("item").map(item_line).unwrap_or_default(),
        "read" => arr("items").iter().map(item_block).collect::<String>() + &format!("# cursor {}\n", v["header"]["cursor"].as_str().unwrap_or("")),
        "threads" => {
            let mut s: String = arr("threads").iter().map(|t| format!("{} ({} replies)", item_line(&t["root"]).trim_end(), t["replies"].as_i64().unwrap_or(0)) + "\n").collect();
            if v["more"].as_bool().unwrap_or(false) {
                s += &format!("# more: --before {}\n", v["next"].as_str().unwrap_or(""));
            }
            s
        }
        "channels" => arr("channels").iter().map(|c| format!("{} ({} items)\n", c["name"].as_str().unwrap_or(""), c.get("lastSeq").and_then(Value::as_i64).unwrap_or(0))).collect(),
        "wait" => {
            let mut s: String = arr("events").iter().map(wait_event).collect();
            s += &format!("# {}cursor {}\n", if v["timedOut"].as_bool().unwrap_or(false) { "timed out; " } else { "" }, v["cursor"].as_str().unwrap_or(""));
            s
        }
        "token" => format!("{}\n", v["token"].as_str().unwrap_or("")),
        "delete" => match v["deleted"].as_bool() {
            Some(true) => format!("deleted the board {}\n", v["board"].as_str().unwrap_or("")),
            _ => format!("no board {} to delete: nothing changed\n", v["board"].as_str().unwrap_or("")),
        },
        _ => format!("{}\n", serde_json::to_string_pretty(v).unwrap_or_default()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_item_block_is_its_header_and_its_own_text_below() {
        let root = json!({"seq": 1, "id": "T", "author": {"principal": "ada"}, "tier": "person", "title": "do it", "text": "line one\n\nline two"});
        assert_eq!(item_block(&root), "#1 T ada [person]: do it\n    line one\n\n    line two\n");
        let reply = json!({"seq": 2, "id": "R", "replyTo": "A", "author": {"principal": "ada", "profile": "fx"}, "tier": "agent", "messageKind": "answer", "text": "yes"});
        assert_eq!(item_block(&reply), "  ↳ #2 R fx via ada [agent] answer\n      yes\n");
        assert_eq!(item_line(&reply), "  ↳ #2 R fx via ada [agent] answer: yes\n");
        let gone = json!({"seq": 3, "id": "D", "tier": "agent", "deleted": true, "replyTo": "A"});
        assert!(item_block(&gone).ends_with("      (deleted)\n"));
    }

    #[test]
    fn wait_prints_the_text_of_an_item_it_woke_on() {
        let e = json!({"type": "mascc.board.item.posted.v1", "channel": "dev", "subject": "R",
            "item": {"seq": 2, "id": "R", "replyTo": "A", "author": {"principal": "ada"}, "tier": "person", "messageKind": "answer", "text": "go left"}});
        assert_eq!(wait_event(&e), "item.posted dev #2 R ada [person] answer\n    go left\n");
        let s = json!({"type": "mascc.board.task.state.v1", "channel": "dev", "subject": "T", "taskState": {"oldState": "input_required", "reason": "answered", "task": {"task": {"state": "active"}}}});
        assert_eq!(wait_event(&s), "task.state dev T: input_required -> active (answered)\n");
        let v = json!({"events": [e], "cursor": "c1", "timedOut": false});
        assert!(human("wait", &v).ends_with("    go left\n# cursor c1\n"));
    }
}
