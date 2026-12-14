//! mascc events (spec/cli.md, spec/grpc.md "Events"): the repository's event stream, read from the store with
//! mascc-stig-live's `events::Reader`, as `mascc serve`'s `Events` call reads it: a replay from a revision, and with
//! `--follow` the events as they come.

use crate::args::{flag, parse_cli, string, with_short, Cli};
use crate::context::require_enabled;
use crate::format::Colors;
use mascc_stig_core::json::stringify;
use mascc_stig_live::events::{Attention, Options, Reader, DEFAULT_COALESCE_MS, KINDS};
use serde_json::Value;

const USAGE: &str = include_str!("../../help/events.txt");

/// Set by SIGINT / SIGTERM: --follow stops (exit 0).
static STOP: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

extern "C" fn on_signal(_: i32) {
    STOP.store(true, std::sync::atomic::Ordering::SeqCst);
}

extern "C" {
    fn signal(sig: i32, handler: extern "C" fn(i32)) -> usize;
}

fn stop_on_signals() {
    // SAFETY: the handler only stores to an atomic, which is async-signal-safe.
    unsafe {
        signal(2, on_signal);
        signal(15, on_signal);
    }
}

fn number(p: &crate::args::Parsed, name: &str) -> Result<Option<i64>, String> {
    match p.str(name) {
        None => Ok(None),
        Some(v) => v.trim().parse::<i64>().ok().filter(|n| *n >= 0).map(Some).ok_or_else(|| format!("--{name} must be a whole number, got '{v}'")),
    }
}

/// One event as a line of text.
fn line(c: &Colors, e: &Value) -> String {
    let s = |v: &Value, k: &str| v.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    let kind = s(e, "kind");
    let w = e.get("work").cloned().unwrap_or(Value::Null);
    let who = if w.is_null() {
        "-".to_string()
    } else {
        let agent = w.get("agent").and_then(Value::as_str).or_else(|| w.get("session").and_then(Value::as_str)).unwrap_or("?");
        let place = w.get("workspaceName").and_then(Value::as_str).or_else(|| w.get("branch").and_then(Value::as_str)).unwrap_or("");
        format!("{agent} ({}) {place}", s(&w, "owner")).trim_end().to_string()
    };
    let files = |e: &Value| -> String {
        let fs = e.get("files").and_then(Value::as_array).cloned().unwrap_or_default();
        let shown: Vec<String> = fs
            .iter()
            .take(3)
            .map(|f| {
                let lines = f.get("lines").and_then(Value::as_array).map(|ls| {
                    ls.iter().filter_map(|l| Some(format!("{}-{}", l.get(0)?.as_i64()?, l.get(1)?.as_i64()?))).collect::<Vec<_>>().join(",")
                });
                match lines.filter(|l| !l.is_empty()) {
                    Some(l) => format!("{}:{l}", s(f, "path")),
                    None => s(f, "path"),
                }
            })
            .collect();
        let more = fs.len().saturating_sub(3);
        format!("{}{}", shown.join(", "), if more > 0 { format!(" (+{more} more)") } else { String::new() })
    };
    let what = match kind.as_str() {
        "begun" => format!("began{}", w.get("task").and_then(Value::as_str).map(|t| format!(" task {t}")).unwrap_or_default()),
        "ended" => s(e, "status"),
        "read" | "wrote" => files(e),
        "warned" => {
            let x = e.get("warning").cloned().unwrap_or(Value::Null);
            format!("[{}] {}: {}", s(&x, "severity"), s(&x, "kind"), s(&x, "sentence"))
        }
        "ready" => format!("ready to land in {}", s(e, "target")),
        "invalidated" => s(e, "reason"),
        "landing" => format!("landing in {}{}", s(e, "target"), if e.get("auto").and_then(Value::as_bool) == Some(true) { " (by mascc)" } else { "" }),
        "landed" | "rejected" | "deferred" => s(e, "summary"),
        "synced" => "brought the target in".into(),
        "peeked" => {
            let what = match e.get("symbol").and_then(Value::as_str) {
                Some(sym) => format!("{sym} in {}", s(e, "path")),
                None => s(e, "path"),
            };
            let via = if s(e, "via") == "warning" { " (shown in a warning)" } else { "" };
            format!("read txn #{}'s unlanded {what}{via}", e.get("peer").and_then(Value::as_i64).unwrap_or(0))
        }
        _ => String::new(),
    };
    let painted = match kind.as_str() {
        "landed" => c.green(&kind),
        "rejected" => c.red(&kind),
        "warned" => c.yellow(&kind),
        k => c.bold(k),
    };
    let rev = e.get("revision").and_then(Value::as_i64).unwrap_or(0);
    let ts = e.get("ts").and_then(Value::as_i64).unwrap_or(0);
    format!("{rev:>6}  {}  {painted:<10}  {}  {what}\n", crate::format::iso(ts), c.cyan(&who))
}

pub fn run(args: &[String]) -> crate::Result<i32> {
    let opts = [
        string("since"),
        string("kinds"),
        string("also"),
        string("txn"),
        string("task"),
        string("owner"),
        string("workspace"),
        string("attention"),
        string("as"),
        string("coalesce"),
        with_short(flag("follow"), 'f'),
        flag("json"),
    ];
    let p = match parse_cli("events", args, &opts, USAGE, false) {
        Cli::Exit(c) => return Ok(if c == 0 { 0 } else { 1 }),
        Cli::Run(p) => p,
    };
    let usage = |m: String| {
        eprintln!("mascc events: {m}");
        Ok(1)
    };
    let (since, txn, coalesce) = match (number(&p, "since"), number(&p, "txn"), number(&p, "coalesce")) {
        (Ok(a), Ok(b), Ok(c)) => (a, b, c),
        (Err(e), _, _) | (_, Err(e), _) | (_, _, Err(e)) => return usage(e),
    };
    let list = |k: &str| -> Vec<String> { k.split(',').map(|x| x.trim().to_string()).filter(|x| !x.is_empty()).collect() };
    let kinds: Option<Vec<String>> = p.str("kinds").map(list);
    let also: Vec<String> = p.str("also").map(list).unwrap_or_default();
    if let Some(k) = kinds.iter().flatten().chain(&also).find(|k| !KINDS.contains(&k.as_str())) {
        return usage(format!("no event kind '{k}': the kinds are {}", KINDS.join(", ")));
    }
    let attention = match p.str("attention") {
        None => Attention::default(),
        Some(a) => match Attention::parse(a) {
            Some(x) => x,
            None => return usage(format!("--attention is one of off, files, symbols, not '{a}'")),
        },
    };
    let Some((ctx, _db)) = require_enabled()? else { return Ok(1) };
    let follow = p.flag("follow");
    let json = p.flag("json");
    let coalesce_ms = coalesce.unwrap_or(DEFAULT_COALESCE_MS);
    let o = Options {
        kinds,
        also,
        txn,
        task: p.str("task").map(str::to_string),
        owner: p.str("owner").map(str::to_string),
        workspace: p.str("workspace").map(str::to_string),
        attention,
        coalesce_ms,
        reader: p.str("as").map(str::trim).filter(|u| !u.is_empty()).map(str::to_string).unwrap_or_else(mascc_stig_core::workspace::this_user),
    };
    let since = if follow { since } else { Some(since.unwrap_or(0)) };
    let mut reader = Reader::open(&ctx, o, since)?;
    let c = Colors::auto();
    let print = |events: Vec<Value>| -> bool {
        use std::io::Write;
        let mut text = String::new();
        for e in &events {
            if json {
                text.push_str(&stringify(e));
                text.push('\n');
            } else {
                text.push_str(&line(&c, e));
            }
        }
        let mut o = std::io::stdout();
        o.write_all(text.as_bytes()).and_then(|_| o.flush()).is_ok()
    };
    if !follow {
        let events = reader.poll()?;
        print(events);
        return Ok(0);
    }
    stop_on_signals();
    let every = std::time::Duration::from_millis(coalesce_ms.max(20) as u64);
    loop {
        let events = reader.poll()?;
        if !print(events) {
            return Ok(0); // the reader of the pipe is gone
        }
        let until = std::time::Instant::now() + every;
        while std::time::Instant::now() < until {
            if STOP.load(std::sync::atomic::Ordering::SeqCst) {
                return Ok(0);
            }
            std::thread::sleep(std::time::Duration::from_millis(20).min(every));
        }
    }
}
