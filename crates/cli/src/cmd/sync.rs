//! `mascc sync` (spec/cli.md `sync`, spec/distributed.md): `--once`, one exchange of this host's log with the other
//! hosts' through refs of the shared remote (mascc-stig-hooks `sync`); without it, the daemon, an exchange per
//! `sync.interval`; `--ack`, the host's acknowledgement of a `--refs-out` export; `rehost`, the store's host renamed;
//! `export` and `apply`, a host's log as a batch file and other hosts' batch files applied (no network).

use super::out;
use crate::args::{flag, parse_cli, string, Cli};
use mascc_stig_core::json::pretty;
use serde_json::json;

const USAGE: &str = include_str!("../../help/sync.txt");

pub fn run(args: &[String]) -> crate::Result<i32> {
    let opts = [
        string("host"),
        string("since"),
        string("out"),
        string("repo"),
        flag("json"),
        flag("once"),
        string("transport"),
        string("command"),
        string("remote"),
        string("remote-id"),
        string("refs-in"),
        string("refs-out"),
        string("ack"),
        string("to"),
        flag("force"),
        string("content"),
        string("have"),
    ];
    let p = match parse_cli("sync", args, &opts, USAGE, true) {
        Cli::Exit(c) => return Ok(c),
        Cli::Run(p) => p,
    };
    let sub = p.positionals.first().map(String::as_str);
    let content = match process_content(p.str("content")) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("mascc sync: {e}");
            return Ok(1);
        }
    };
    let usage_error = |what: &str| {
        eprint!("mascc sync: {what}\n\n{USAGE}");
        Ok(1)
    };
    match sub {
        Some("compact") => {
            if p.positionals.len() != 1 || p.values.keys().any(|k| !matches!(k.as_str(), "repo" | "json" | "remote" | "remote-id"))
                || (p.has("remote-id") && !p.has("remote")) || p.str("remote").is_some_and(|r| r.is_empty() || r.starts_with('-')) {
                return usage_error("compact accepts only --repo, --json and --remote <git remote> [--remote-id <id>]");
            }
            let Some((ctx, db)) = crate::context::require_enabled_for_host(p.str("repo"))? else { return Ok(1) };
            match mascc_stig_hooks::sync::compact(&ctx, &db, p.str("remote"), p.str("remote-id")) {
                Ok(report) => {
                    if p.flag("json") {
                        out(&format!("{}\n", pretty(&report)));
                    } else {
                        out(&format!("Packed {} entries, saved {} payload bytes, removed {} remote batch commits.\n",
                            report["packed"], report["payloadBytesSaved"], report["commitsRemoved"]));
                    }
                    Ok(0)
                }
                Err(e) => fail(&e),
            }
        }
        Some("export") => {
            if p.positionals.len() > 1 {
                return usage_error("export takes no file (use --out <file>)");
            }
            let since = match p.str("since").map(str::parse::<i64>) {
                None => 0,
                Some(Ok(n)) if n >= 0 => n,
                Some(_) => return usage_error("--since takes a sequence number (0 or more)"),
            };
            if let Some(h) = p.str("host").filter(|h| !mascc_stig_store::log::valid_host(h)) {
                return usage_error(&format!("{h:?} is not a host name ([A-Za-z0-9][A-Za-z0-9._-]{{0,63}})"));
            }
            let Some((ctx, db)) = crate::context::require_enabled_for_host(p.str("repo"))? else { return Ok(1) };
            let floor = match mascc_stig_hooks::content::floor(&ctx, content) {
                Ok(f) => f,
                Err(e) => {
                    eprintln!("mascc sync: {e}");
                    return Ok(1);
                }
            };
            let (text, n) = mascc_stig_hooks::log::export(&ctx, &db, p.str("host"), since, floor).map_err(crate::Error::Msg)?;
            let host = match p.str("host") {
                Some(h) => h.to_string(),
                None => mascc_stig_store::log::store_host(&db)?,
            };
            match p.str("out") {
                Some(file) => {
                    std::fs::write(file, &text).map_err(|e| crate::Error::Msg(format!("writing {file}: {e}")))?;
                    if p.flag("json") {
                        out(&format!("{}\n", pretty(&json!({ "host": host, "entries": n, "out": file }))));
                    } else {
                        out(&format!("{n} entries of host {host} written to {file}\n"));
                    }
                }
                None => out(&text),
            }
            Ok(0)
        }
        Some("apply") => {
            let files = &p.positionals[1..];
            if files.is_empty() {
                return usage_error("apply takes one or more batch files");
            }
            // Applying runs the hook's analyses (tree-sitter walks deep trees recursively): on a thread with a large stack.
            crate::cmd::land::big_stack(|| apply(&p, files))
        }
        Some("rehost") => {
            let Some(to) = p.str("to") else { return usage_error("rehost needs --to <host>") };
            if !mascc_stig_store::log::valid_host(to) {
                return usage_error(&format!("{to:?} is not a host name ([A-Za-z0-9][A-Za-z0-9._-]{{0,63}})"));
            }
            let Some((ctx, db)) = crate::context::require_enabled_for_host(p.str("repo"))? else { return Ok(1) };
            match mascc_stig_hooks::sync::rehost(&ctx, &db, to, p.flag("force")) {
                Ok((from, to)) => {
                    if p.flag("json") {
                        out(&format!("{}\n", pretty(&json!({ "from": from, "to": to }))));
                    } else {
                        out(&format!("this store is host {to}'s now (was {from}); run its processes with MASCC_MACHINE={to}\n"));
                    }
                    Ok(0)
                }
                Err(e) => fail(&e),
            }
        }
        Some("remote-id") => {
            let [_, url] = p.positionals.as_slice() else { return usage_error("remote-id takes one URL (or path) of a remote") };
            let id = mascc_stig_hooks::sync::remote_identity(url);
            if p.flag("json") {
                out(&format!("{}\n", pretty(&json!({ "url": url, "remoteId": id }))));
            } else {
                out(&format!("{id}\n"));
            }
            Ok(0)
        }
        Some("adopt") => {
            if !p.flag("force") {
                return usage_error(
                    "adopt needs --force: this store continues its host's log on the remote, and the events the store that wrote it never pushed are lost",
                );
            }
            if p.str("refs-out").is_some() || p.str("have").is_some() {
                return usage_error("adopt reads the remote's log (--refs-in, or a transport); it pushes nothing (the next sync --once does)");
            }
            crate::cmd::land::big_stack(|| adopt(&p, content))
        }
        Some(other) => usage_error(&format!("unknown subcommand '{other}'")),
        None => {
            if let Some(dir) = p.str("ack") {
                let Some((ctx, db)) = crate::context::require_enabled_for_host(p.str("repo"))? else { return Ok(1) };
                return match mascc_stig_hooks::sync::ack(&ctx, &db, std::path::Path::new(dir)) {
                    Ok(a) => {
                        if p.flag("json") {
                            out(&format!("{}\n", pretty(&a.to_json())));
                        } else {
                            out(&format!("{} refs acknowledged, {} already there, {} moved on since\n", a.updated.len(), a.already.len(), a.moved.len()));
                        }
                        Ok(0)
                    }
                    Err(e) => fail(&e),
                };
            }
            let transport = p.str("transport");
            if transport.is_some_and(|t| t != "git" && t != "command") {
                return usage_error("--transport takes git or command");
            }
            if (p.str("refs-in").is_some() || p.str("refs-out").is_some()) && (transport.is_some() || p.str("command").is_some()) {
                return usage_error("--refs-in and --refs-out are the host's transport: not with --transport or --command");
            }
            if p.str("have").is_some() && p.str("refs-out").is_none() {
                return usage_error("--have goes with --refs-out (the commits the remote has, which push.bundle never carries)");
            }
            if !p.flag("once") && (p.str("refs-in").is_some() || p.str("refs-out").is_some()) {
                return usage_error("--refs-in and --refs-out go with --once (the host runs each exchange)");
            }
            crate::cmd::land::big_stack(|| exchange(&p, content))
        }
    }
}

/// `--have <commit>[,<commit>…]`: commits the remote has (the host knows its branches).
fn haves(p: &crate::args::Parsed) -> Vec<String> {
    p.str("have").map(|h| h.split([',', ' ', '\n']).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string).collect()).unwrap_or_default()
}

/// The content policy this process asks for (spec/distributed.md §7): `--content`, `MASCC_SYNC_CONTENT`, the stricter of
/// the two when both are given (nothing here loosens a `metadata`). A value other than `full` or `metadata` is an error.
pub fn process_content(arg: Option<&str>) -> Result<Option<&'static str>, String> {
    let given = arg.map(|a| mascc_stig_core::policy::parse_content(a, "--content")).transpose()?;
    let env = mascc_stig_core::policy::env_content()?;
    Ok(match (given, env) {
        (Some(a), Some(b)) => Some(mascc_stig_core::policy::stricter_content(a, b)),
        (a, b) => a.or(b),
    })
}

fn fail(e: &mascc_stig_hooks::sync::SyncError) -> crate::Result<i32> {
    eprintln!("mascc sync: {e}");
    Ok(match e {
        mascc_stig_hooks::sync::SyncError::Busy => mascc_stig_hooks::sync::EXIT_BUSY,
        _ => 1,
    })
}

/// `--once`: one exchange; without it, the daemon: an exchange per `sync.interval` (`sync.idle_interval` after one that
/// brought and sent nothing), until it is stopped.
fn exchange(p: &crate::args::Parsed, content: Option<&'static str>) -> crate::Result<i32> {
    use mascc_stig_hooks::sync::{self as s, SyncError};
    let Some((ctx, db)) = crate::context::require_store_for_host(p.str("repo"))? else { return Ok(1) };
    let policy = mascc_stig_core::load_policy(Some(&ctx.repo.workspace_root), &ctx.repo.common_dir).unwrap_or_else(|_| mascc_stig_core::default_policy());
    let Some(o) = options(p, &policy, content) else { return Ok(1) };
    if p.flag("once") {
        return match s::exchange(&ctx, &db, &o) {
            Ok(r) => {
                report(p, &r, true);
                Ok(if r.errors.is_empty() && r.newer.is_empty() { 0 } else { 1 })
            }
            Err(e) => fail(&e),
        };
    }
    loop {
        let wait = match s::exchange(&ctx, &db, &o) {
            Ok(r) => {
                // A host's log stopped at a newer format is said when it stops, not at every exchange after.
                if r.busy() || !r.errors.is_empty() || !r.newly_stopped.is_empty() {
                    report(p, &r, false);
                }
                if r.busy() {
                    policy.sync.interval_ms
                } else {
                    policy.sync.idle_interval_ms.max(policy.sync.interval_ms)
                }
            }
            Err(SyncError::Busy) => policy.sync.interval_ms,
            Err(e) => {
                eprintln!("mascc sync: {e}");
                policy.sync.interval_ms
            }
        };
        std::thread::sleep(std::time::Duration::from_millis(wait.max(50) as u64));
    }
}

/// `sync adopt --force`: this store continues its host's log on the remote (spec/distributed.md §5).
fn adopt(p: &crate::args::Parsed, content: Option<&'static str>) -> crate::Result<i32> {
    let Some((ctx, db)) = crate::context::require_store_for_host(p.str("repo"))? else { return Ok(1) };
    let policy = mascc_stig_core::load_policy(Some(&ctx.repo.workspace_root), &ctx.repo.common_dir).unwrap_or_else(|_| mascc_stig_core::default_policy());
    let Some(o) = options(p, &policy, content) else { return Ok(1) };
    match mascc_stig_hooks::sync::adopt(&ctx, &db, &o) {
        Ok(a) => {
            if p.flag("json") {
                out(&format!("{}\n", pretty(&a.to_json())));
            } else if a.already {
                out(&format!("host {}'s log on the remote is this store's already: nothing to adopt\n", a.host));
            } else {
                out(&format!(
                    "this store continues host {}'s log after entry {} (written by store {}): {} entries of its own renumbered, its works numbered after {}, {} works of the old store ended; the next `mascc sync --once` pushes\n",
                    a.host,
                    a.continues_after,
                    a.from_store,
                    a.renumbered,
                    a.works_after,
                    a.ended.len()
                ));
            }
            Ok(0)
        }
        Err(e) => fail(&e),
    }
}

/// The exchange's options from the command line and the policy (None: an error was said).
fn options(p: &crate::args::Parsed, policy: &mascc_stig_core::Policy, content: Option<&'static str>) -> Option<mascc_stig_hooks::sync::Options> {
    use mascc_stig_hooks::sync::{self as s, Options, Transport};
    let remote = p.str("remote").map(str::to_string).unwrap_or_else(|| policy.sync.remote.clone());
    let transport = if p.str("refs-in").is_some() || p.str("refs-out").is_some() {
        Transport::Host { refs_in: p.str("refs-in").map(Into::into), refs_out: p.str("refs-out").map(Into::into), haves: haves(p), remote: remote.clone() }
    } else {
        let kind = p.str("transport").or(p.str("command").map(|_| "command")).unwrap_or(match policy.sync.transport {
            "command" => "command",
            _ => "git",
        });
        if kind == "command" {
            let Some(command) = p.str("command").map(str::to_string).or_else(|| policy.sync.command.clone()) else {
                eprintln!("mascc sync: the command transport needs --command <program> or sync.command in the policy");
                return None;
            };
            Transport::Command { command, remote }
        } else {
            Transport::Git { remote }
        }
    };
    let remote_id = p.str("remote-id").map(str::to_string).or_else(s::env_remote_id);
    Some(Options { transport, remote_id, idle_ms: policy.sync.idle_interval_ms, push_only: false, lock_wait: std::time::Duration::ZERO, content })
}

/// An exchange's report: the JSON, or a line on stdout and its errors on stderr, with one line per host whose log
/// stopped at a newer format (`all_newer`: every such host; else those that stopped in this exchange).
fn report(p: &crate::args::Parsed, r: &mascc_stig_hooks::sync::Report, all_newer: bool) {
    if p.flag("json") {
        out(&format!("{}\n", pretty(&r.to_json())));
        return;
    }
    let applied: i64 = r.applied.iter().map(|a| a.applied).sum();
    let hosts: Vec<String> = r.applied.iter().filter(|a| a.applied > 0).map(|a| a.host.clone()).collect();
    let mut line = format!("host {}: {applied} entries applied", r.host);
    if !hosts.is_empty() {
        line.push_str(&format!(" (of {})", hosts.join(", ")));
    }
    let unknown: i64 = r.applied.iter().map(|a| a.unknown).sum();
    if unknown > 0 {
        line.push_str(&format!(", {unknown} of a kind this mascc doesn't know skipped"));
    }
    match r.batch {
        Some((_, to, n)) => line.push_str(&format!("; batch of {n} entries (to {to})")),
        None => line.push_str("; no batch"),
    }
    let wip = r.updates.iter().filter(|u| u.reference.starts_with("refs/mascc/wip/")).count();
    line.push_str(&format!(", {wip} work-in-progress refs"));
    if r.content == mascc_stig_core::policy::CONTENT_METADATA || r.states > 0 {
        line.push_str(&format!(", {} work states (content: metadata)", r.states));
    }
    line.push_str(&format!("; {}\n", match r.outcome {
        "pushed" => "pushed",
        "written" => "written for the host to push (then --ack)",
        _ => "nothing to push",
    }));
    out(&line);
    for e in &r.errors {
        eprintln!("mascc sync: {e}");
    }
    for n in r.newer.iter().filter(|n| all_newer || r.newly_stopped.contains(&n.host)) {
        eprintln!("mascc sync: {n}");
    }
}

fn apply(p: &crate::args::Parsed, files: &[String]) -> crate::Result<i32> {
    let Some((ctx, db)) = crate::context::require_enabled_for_host(p.str("repo"))? else { return Ok(1) };
    let mut done = vec![];
    for file in files {
        let text = match std::fs::read_to_string(file) {
            Ok(t) => t,
            Err(e) => {
                eprintln!("mascc sync: reading {file}: {e}");
                return Ok(1);
            }
        };
        match mascc_stig_hooks::log::apply(&ctx, &db, &text) {
            Ok(a) => {
                if !p.flag("json") {
                    let unknown = if a.unknown > 0 { format!(", {} of a kind this mascc doesn't know skipped", a.unknown) } else { String::new() };
                    out(&format!("{file}: host {}: {} applied, {} applied before{unknown}; last applied {}\n", a.host, a.applied, a.skipped, a.last));
                }
                done.push(a.to_json());
            }
            Err(e) => {
                eprintln!("mascc sync: {file}: {e}");
                if p.flag("json") {
                    out(&format!("{}\n", pretty(&json!({ "batches": done, "error": format!("{file}: {e}") }))));
                }
                return Ok(1);
            }
        }
    }
    // Two hosts' works of one task, now that both are known here: the later joins the earlier.
    let joined = match mascc_stig_hooks::log::join_works(&db) {
        Ok(j) => j,
        Err(e) => {
            eprintln!("mascc sync: joining the works of one task: {e}");
            return Ok(1);
        }
    };
    if p.flag("json") {
        let joined: Vec<_> = joined.iter().map(|j| json!({ "work": j.gid, "into": j.into, "here": j.mine })).collect();
        out(&format!("{}\n", pretty(&json!({ "batches": done, "joined": joined }))));
    } else {
        for j in &joined {
            out(&format!("work {} joined {} (one task, begun on two hosts)\n", j.gid, j.into));
        }
    }
    Ok(0)
}

/// After a prepare or a landing that succeeded: push this host's news at once, when the repository syncs
/// (`sync.transport`; spec/distributed.md §5). The repository is `--repo`'s, else `MASCC_REPO`'s, else the current
/// directory's. Nothing is said: errors go to the state directory's error log.
pub fn push_after(cmd: &str, args: &[String]) {
    let repo = args.iter().position(|a| a == "--repo").and_then(|i| args.get(i + 1)).cloned().or_else(|| std::env::var("MASCC_REPO").ok().filter(|v| !v.trim().is_empty()));
    let dir = repo.map(std::path::PathBuf::from).unwrap_or_else(mascc_stig_hooks::context::cwd);
    let Some(ctx) = mascc_stig_hooks::context::resolve_context(&dir).filter(|c| c.is_enabled()) else { return };
    let Ok(db) = mascc_stig_store::SqliteStore::open(&ctx.db_path, mascc_stig_store::StoreOptions::default()) else { return };
    mascc_stig_hooks::sync::push_now(&ctx, &db, cmd);
}
