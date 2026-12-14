//! `mascc task` (also `mascc board task`): the board's tasks and claims from the command line (spec/board.md §5,
//! §6, spec/cli.md). Each command is one call of mascc.board.v1, made like `mascc board`'s (the same connection
//! options, `--json`, and errors with their code, reason and next step), except `get` (a `Read` of the task's thread)
//! and `run` (§6.7): claim, run a command while renewing the claim, settle by its exit code.

use super::{connect, draft, json, report_as, text_arg, usage_err, Args, Fail};
use mascc_board_server::client::Client;
use mascc_proto::board::v1 as pb;
use serde_json::{json as obj, Value};
use std::collections::VecDeque;
use std::io::{BufRead, Write};
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const USAGE: &str = include_str!("../../help/task.txt");

/// The switches of `mascc task`, besides the common ones.
const SWITCHES: &[&str] = &["--unpin", "--thread", "--in-review"];

/// The environment of `run`'s command: the task and the claim's fencing token. The commands that take a task and a
/// claim token default to them, so the command can renew (with progress), reply, or block under the claim.
const ENV_TASK: &str = "MASCC_BOARD_TASK";
/// The task's short key (`dev-12`, spec/board.md §15.1), beside its id in `run`'s command.
const ENV_TASK_KEY: &str = "MASCC_BOARD_TASK_KEY";
const ENV_TOKEN: &str = "MASCC_BOARD_TASK_TOKEN";

/// `run`: how many of the command's last output lines a failure's result keeps, and the result's limit (§5.1).
const TAIL_LINES: usize = 20;
const RESULT_BYTES: usize = 4096;
/// A task's progress, at most (board.md §6.3): what a handed-in run keeps of its output.
const PROGRESS_BYTES: usize = 1024;
/// `run`: how long a stopped command has between SIGTERM and SIGKILL (§6.7).
const KILL_AFTER: Duration = Duration::from_secs(10);
/// The shortest deadline of a renewal in `run` (unless a third of the lease is shorter).
const RENEW_DEADLINE_MIN: Duration = Duration::from_secs(3);
/// `run`'s exit codes of its own (as timeout(1)): the claim was lost while the command ran, and a board error.
const EXIT_LOST: i32 = 124;
const EXIT_BOARD: i32 = 125;
/// `claim` and `run` with `--wait-ms`: the least time between two claims while no task is ready.
const CLAIM_RETRY: Duration = Duration::from_secs(1);

fn report(e: &Fail, as_json: bool) -> i32 {
    if e.code == "usage" {
        let e = pb::BoardError { next: "See `mascc task --help`.".into(), ..e.clone() };
        return report_as("mascc task", &e, as_json);
    }
    report_as("mascc task", e, as_json)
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
    // `run [options] -- <cmd>...`: the command after the first `--` is not parsed.
    let (opts, command) = match argv[1..].iter().position(|s| s == "--") {
        Some(i) if cmd == "run" => (&argv[1..1 + i], &argv[2 + i..]),
        _ => (&argv[1..], &argv[..0]),
    };
    let a = match Args::parse(opts, SWITCHES) {
        Ok(a) => a,
        Err(e) => return report(&e, opts.iter().any(|s| s == "--json")),
    };
    if a.has("--help") || a.has("-h") {
        print!("{USAGE}");
        return 0;
    }
    let as_json = a.has("--json");
    if cmd == "run" {
        return run_cmd(&a, command, as_json);
    }
    let out = match cmd {
        "create" => create(&a),
        "plan" => plan(&a),
        "list" => list(&a),
        "ready" => ready(&a),
        "get" => get(&a),
        "claim" => claim(&a),
        "renew" => renew(&a),
        "release" => release(&a),
        "block" => block(&a),
        "unblock" => unblock(&a),
        "complete" => settle(&a, true),
        "fail" => settle(&a, false),
        "cancel" => cancel(&a),
        "assign" => assign(&a),
        "link" => link(&a),
        "depend" => depend(&a),
        "unlink" => unlink(&a),
        _ => Err(usage_err(format!("unknown task command {cmd:?}"))),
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

// ---------------------------------------------------------------- arguments

/// An actor by name, as `mascc board`'s `--to`.
fn actor(s: &str) -> Result<pb::Actor, Fail> {
    super::actor_arg(s)
}

/// The task: the positional at `i`, else `MASCC_BOARD_TASK` (in `run`'s command).
fn task_arg(a: &Args, i: usize) -> Result<String, Fail> {
    a.pos.get(i).cloned().or_else(|| super::env(ENV_TASK)).ok_or_else(|| usage_err("missing the task (or MASCC_BOARD_TASK)"))
}

/// The claim's fencing token: `--claim-token`, else `MASCC_BOARD_TASK_TOKEN` when the task is `MASCC_BOARD_TASK` (by its id, or
/// its short key `MASCC_BOARD_TASK_KEY`).
fn token_arg(a: &Args, task: &str) -> Result<Option<i64>, Fail> {
    if let Some(t) = a.num("claim-token")? {
        return Ok(Some(t));
    }
    if super::env(ENV_TASK).as_deref() == Some(task) || super::env(ENV_TASK_KEY).as_deref() == Some(task) {
        if let Some(t) = super::env(ENV_TOKEN) {
            return t.parse().map(Some).map_err(|_| usage_err(format!("{ENV_TOKEN}={t}: a number")));
        }
    }
    Ok(None)
}

fn need_token(a: &Args, task: &str) -> Result<i64, Fail> {
    token_arg(a, task)?.ok_or_else(|| pb::BoardError {
        code: "usage".into(),
        message: format!("{task}: the claim's fencing token is needed"),
        next: "Give --claim-token <token> (the token `mascc task claim` printed), or run under `mascc task run`, which sets MASCC_BOARD_TASK_TOKEN.".into(),
        ..Default::default()
    })
}

pub(crate) fn state_arg(s: &str) -> Result<pb::TaskState, Fail> {
    pb::TaskState::from_str_name(&format!("TASK_STATE_{}", s.to_uppercase().replace('-', "_")))
        .filter(|s| *s != pb::TaskState::Unspecified)
        .ok_or_else(|| usage_err(format!("{s}: a task state is open, claimed, active, input_required, in_review, done, failed or canceled")))
}

fn lease(a: &Args) -> Result<Option<i64>, Fail> {
    a.num("lease-ms")
}

fn header(r: &Option<pb::ResponseHeader>) -> Value {
    json::header(r)
}

fn items(v: &[pb::Item]) -> Value {
    v.iter().map(json::item).collect()
}

/// The task's fields as a draft: `create`'s flags, or one task of a plan file.
fn task_draft(a: &Args, title: String, text: String) -> Result<pb::TaskDraft, Fail> {
    let d = draft(a, String::new())?;
    let acceptance = match (a.get("accept"), a.get("accept-command")) {
        (None, None) => None,
        (t, c) => Some(pb::Acceptance { text: t.unwrap_or_default(), command: c }),
    };
    Ok(pb::TaskDraft {
        title,
        text,
        labels: d.labels,
        data: d.data,
        refs: d.refs,
        owner: a.get("owner").map(|o| actor(&o)).transpose()?,
        pinned: a.get("for").map(|o| actor(&o)).transpose()?,
        acceptance,
        scope: a.all("scope"),
        max_attempts: a.num("max-attempts")?.map(|n| n as i32),
        needs: a.all("needs"),
        parent: a.get("parent"),
    })
}

/// A task of a plan file (see `help/task.txt`).
fn planned(i: usize, t: &Value) -> Result<pb::PlannedTask, Fail> {
    let at = |m: String| usage_err(format!("tasks[{i}]: {m}"));
    let o = t.as_object().ok_or_else(|| at("a task is an object".into()))?;
    let s = |k: &str| o.get(k).and_then(Value::as_str).map(str::to_string);
    let strings = |k: &str| -> Result<Vec<String>, Fail> {
        match o.get(k) {
            None | Some(Value::Null) => Ok(vec![]),
            Some(Value::String(s)) => Ok(vec![s.clone()]),
            Some(Value::Array(a)) => a.iter().map(|v| v.as_str().map(str::to_string).ok_or_else(|| at(format!("{k}: strings")))).collect(),
            Some(_) => Err(at(format!("{k}: a string or a list of strings"))),
        }
    };
    let key = s("key").ok_or_else(|| at("no key: every task of a plan has a \"key\" its edges name it by".into()))?;
    let actor_of = |k: &str| s(k).map(|a| actor(&a).map_err(|e| at(format!("{k}: {}", e.message)))).transpose();
    let labels = match o.get("labels") {
        None | Some(Value::Null) => Default::default(),
        Some(Value::Object(m)) => m.iter().map(|(k, v)| v.as_str().map(|v| (k.clone(), v.to_string())).ok_or_else(|| at(format!("labels.{k}: a string")))).collect::<Result<_, _>>()?,
        Some(_) => return Err(at("labels: an object of strings".into())),
    };
    let acceptance = match o.get("acceptance") {
        None | Some(Value::Null) => None,
        Some(Value::String(t)) => Some(pb::Acceptance { text: t.clone(), command: None }),
        Some(Value::Object(m)) => Some(pb::Acceptance {
            text: m.get("text").and_then(Value::as_str).unwrap_or_default().to_string(),
            command: m.get("command").and_then(Value::as_str).map(str::to_string),
        }),
        Some(_) => return Err(at("acceptance: a string, or {\"text\", \"command\"}".into())),
    };
    let refs = strings("refs")?
        .iter()
        .map(|r| r.split_once(':').map(|(k, v)| pb::Ref { kind: k.into(), value: v.into(), repo: None }).ok_or_else(|| at(format!("refs: {r}: kind:value"))))
        .collect::<Result<_, _>>()?;
    let data = match o.get("data") {
        None | Some(Value::Null) => vec![],
        Some(Value::Array(a)) => a
            .iter()
            .map(|b| {
                let schema = b.get("schema").and_then(Value::as_str).ok_or_else(|| at("data: each block has a \"schema\"".into()))?;
                let version = b.get("version").and_then(Value::as_i64).ok_or_else(|| at("data: each block has a \"version\" number".into()))?;
                Ok(pb::DataBlock { schema: schema.into(), version: version as i32, data: b.get("data").map(json::to_value) })
            })
            .collect::<Result<_, Fail>>()?,
        Some(_) => return Err(at("data: a list of {\"schema\", \"version\", \"data\"}".into())),
    };
    let max_attempts = match o.get("maxAttempts").or_else(|| o.get("max_attempts")) {
        None | Some(Value::Null) => None,
        Some(v) => Some(v.as_i64().ok_or_else(|| at("maxAttempts: a number".into()))? as i32),
    };
    let task = pb::TaskDraft {
        title: s("title").unwrap_or_default(),
        text: s("text").unwrap_or_default(),
        labels,
        data,
        refs,
        owner: actor_of("owner")?,
        pinned: if o.contains_key("for") { actor_of("for")? } else { actor_of("pinned")? },
        acceptance,
        scope: strings("scope")?,
        max_attempts,
        needs: strings("needs")?,
        parent: s("parent"),
    };
    Ok(pb::PlannedTask { key, task: Some(task) })
}

fn read_file(file: &str) -> Result<String, Fail> {
    if file == "-" {
        let mut s = String::new();
        std::io::Read::read_to_string(&mut std::io::stdin(), &mut s).map_err(|e| usage_err(format!("stdin: {e}")))?;
        return Ok(s);
    }
    std::fs::read_to_string(file).map_err(|e| usage_err(format!("{file}: {e}")))
}

// ---------------------------------------------------------------- the commands

const TASK_FLAGS: &[&str] = &["label", "ref", "data", "owner", "for", "accept", "accept-command", "scope", "max-attempts", "needs", "parent", "key"];

/// `create <channel> <title> [<text|->] [task options]`.
fn create(a: &Args) -> Result<Value, Fail> {
    a.only(TASK_FLAGS)?;
    let channel = a.pos(0, "the channel")?;
    let title = a.pos(1, "the title")?;
    let text = if a.pos.len() > 2 { text_arg(a, 2)? } else { String::new() };
    let task = task_draft(a, title, text)?;
    let c = connect(a)?;
    let req = pb::CreateTaskRequest { channel, task: Some(task), idempotency_key: a.get("key").unwrap_or_default() };
    let r = c.call(|mut s| async move { s.create_task(req).await })?;
    Ok(obj!({ "header": header(&r.header), "task": r.task.as_ref().map(json::item), "edges": r.edges.iter().map(json::edge).collect::<Vec<_>>() }))
}

/// `plan [<channel>] <file|-> [--key K]`: the file is `{"channel"?, "tasks": [...], "edges"?: [...]}` or a list of tasks.
fn plan(a: &Args) -> Result<Value, Fail> {
    a.only(&["key"])?;
    let (channel, file) = match a.pos.len() {
        1 => (None, a.pos[0].clone()),
        2 => (Some(a.pos[0].clone()), a.pos[1].clone()),
        _ => return Err(usage_err("plan [<channel>] <file|->")),
    };
    let text = read_file(&file)?;
    let doc: Value = serde_json::from_str(&text).map_err(|e| usage_err(format!("{file}: not JSON: {e}")))?;
    let (tasks, edges, file_channel, file_key) = match &doc {
        Value::Array(t) => (t.clone(), vec![], None, None),
        Value::Object(o) => (
            o.get("tasks").and_then(Value::as_array).cloned().ok_or_else(|| usage_err(format!("{file}: no \"tasks\" list")))?,
            o.get("edges").and_then(Value::as_array).cloned().unwrap_or_default(),
            o.get("channel").and_then(Value::as_str).map(str::to_string),
            o.get("key").and_then(Value::as_str).map(str::to_string),
        ),
        _ => return Err(usage_err(format!("{file}: a plan is an object with \"tasks\", or a list of tasks"))),
    };
    let channel = channel.or(file_channel).ok_or_else(|| usage_err("no channel: give it before the file, or as \"channel\" in it"))?;
    let tasks = tasks.iter().enumerate().map(|(i, t)| planned(i, t)).collect::<Result<Vec<_>, _>>()?;
    let edges = edges
        .iter()
        .enumerate()
        .map(|(i, e)| {
            let s = |k: &[&str]| k.iter().find_map(|k| e.get(*k).and_then(Value::as_str)).map(str::to_string);
            match (s(&["from", "fromItem"]), s(&["to", "toItem"]), s(&["type"])) {
                (Some(f), Some(t), Some(ty)) => Ok(pb::PlannedEdge { from_item: f, to_item: t, r#type: ty }),
                _ => Err(usage_err(format!("edges[{i}]: {{\"from\", \"to\", \"type\"}}"))),
            }
        })
        .collect::<Result<Vec<_>, _>>()?;
    let c = connect(a)?;
    let req = pb::PlanTasksRequest { channel, tasks, edges, idempotency_key: a.get("key").or(file_key).unwrap_or_default() };
    let r = c.call(|mut s| async move { s.plan_tasks(req).await })?;
    let ids: serde_json::Map<String, Value> = r.ids.iter().map(|(k, v)| (k.clone(), Value::from(v.clone()))).collect::<std::collections::BTreeMap<_, _>>().into_iter().collect();
    Ok(obj!({ "header": header(&r.header), "ids": ids, "tasks": items(&r.tasks), "edges": r.edges.iter().map(json::edge).collect::<Vec<_>>() }))
}

/// `list [<channel|prefix/>] [--state S]... [--owner A] [--holder A] [--label k[=v]]... [--before C] [--limit N]`.
fn list(a: &Args) -> Result<Value, Fail> {
    a.only(&["state", "owner", "holder", "label", "before", "limit"])?;
    let states = a.all("state").iter().flat_map(|s| s.split(',').map(str::to_string).collect::<Vec<_>>()).filter(|s| !s.is_empty()).map(|s| state_arg(&s).map(|s| s as i32)).collect::<Result<_, _>>()?;
    let req = pb::ListTasksRequest {
        channel: a.pos.first().cloned().unwrap_or_default(),
        states,
        owner: a.get("owner"),
        holder: a.get("holder"),
        labels: a.all("label"),
        before: a.get("before"),
        limit: a.num("limit")?.map(|n| n as i32),
    };
    let c = connect(a)?;
    let r = c.call(|mut s| async move { s.list_tasks(req).await })?;
    Ok(obj!({ "header": header(&r.header), "tasks": items(&r.tasks), "more": r.more }))
}

/// `ready [<channel|prefix/>] [--label k[=v]]... [--limit N]`.
fn ready(a: &Args) -> Result<Value, Fail> {
    a.only(&["label", "limit"])?;
    let req = pb::ReadyTasksRequest { channel: a.pos.first().cloned().unwrap_or_default(), labels: a.all("label"), limit: a.num("limit")?.map(|n| n as i32) };
    let c = connect(a)?;
    let r = c.call(|mut s| async move { s.ready_tasks(req).await })?;
    Ok(obj!({ "header": header(&r.header), "tasks": items(&r.tasks) }))
}

/// `get <task> [--thread [--since <item|seq>]]`: the task (the root of its thread), and with `--thread` the thread's
/// items; with `--since`, only those after that item (its id, its short key, or its seq).
/// `run`'s sleep check: the time the wall clock moved past the monotonic one between two looks (`mono` and `wall`
/// elapsed), when more than `interval` (the time between renewals); None otherwise (a clock set back, a short pause).
fn slept(mono: Duration, wall: Duration, interval: Duration) -> Option<Duration> {
    let gap = wall.saturating_sub(mono);
    (gap > interval).then_some(gap)
}

fn get(a: &Args) -> Result<Value, Fail> {
    a.only(&["since"])?;
    let since = a.get("since");
    if since.is_some() && !a.has("--thread") {
        return Err(usage_err("get: --since reads the thread: give --thread with it"));
    }
    let task = task_arg(a, 0)?;
    let c = connect(a)?;
    // `Read` without a cursor gives the newest items: page back to the root, the thread's first.
    let mut all: Vec<pb::Item> = vec![];
    let mut before = None;
    let mut head = None;
    loop {
        let req = pb::ReadRequest { scope: Some(pb::read_request::Scope::Thread(task.clone())), after: None, before: before.clone(), limit: Some(500), from_start: false, ..Default::default() };
        let r = c.call(|mut s| async move { s.read(req).await })?;
        head.get_or_insert(r.header);
        let more = r.more;
        let mut page = r.items;
        before = page.first().map(|i| i.id.clone());
        page.append(&mut all);
        all = page;
        // The root is the thread's first item: once read, there is nothing before it.
        if !more || before.is_none() || all.iter().any(|i| i.id == task || i.short_key == task) {
            break;
        }
    }
    // The task by its id or its short key (board.md §15.1).
    let root = all.iter().find(|i| i.id == task || i.short_key == task).cloned();
    let Some(root) = root.filter(|r| r.task.is_some()) else {
        return Err(pb::BoardError {
            code: "not-found".into(),
            reason: "task".into(),
            message: format!("{task} is not a task"),
            next: "Check the id; `mascc task list` finds tasks.".into(),
            ..Default::default()
        });
    };
    let mut v = obj!({ "header": header(&head.flatten()), "task": json::item(&root) });
    if let Some(since) = since {
        let seq = since_seq(&all, &since)?;
        all.retain(|i| i.seq > seq);
        v["since"] = seq.into();
    }
    if a.has("--thread") {
        v["items"] = items(&all);
    }
    Ok(v)
}

/// `get --since`'s item as a seq in the thread's channel: an item of the thread by its id or short key, or a seq.
fn since_seq(thread: &[pb::Item], since: &str) -> Result<i64, Fail> {
    if let Some(i) = thread.iter().find(|i| i.id == since || i.short_key == since) {
        return Ok(i.seq);
    }
    since.trim_start_matches('#').parse::<i64>().map_err(|_| pb::BoardError {
        code: "not-found".into(),
        reason: "item".into(),
        message: format!("--since {since}: no item of this thread has that id or short key, and it is not a seq"),
        next: "Give an item of the thread (its id, its short key like dev-12, or its seq: the number after `#`).".into(),
        ..Default::default()
    })
}

fn claimed(r: &pb::ClaimTaskResponse) -> Value {
    obj!({ "header": header(&r.header), "task": r.task.as_ref().map(json::item), "claim": r.claim.as_ref().map(json::claim) })
}

/// The `ClaimTask` of `claim` and `run`: a named task, or the oldest ready one with `--ready`.
fn claim_request(a: &Args) -> Result<pb::ClaimTaskRequest, Fail> {
    let which = match (a.pos.first(), a.get("ready")) {
        (Some(t), None) => pb::claim_task_request::Which::Task(t.clone()),
        (None, Some(c)) => pb::claim_task_request::Which::ReadyIn(c),
        _ => return Err(usage_err("name the task, or --ready <channel|prefix/> for the oldest ready one")),
    };
    Ok(pb::ClaimTaskRequest { which: Some(which), labels: a.all("label"), lease_ms: lease(a)?, wait_ms: a.num("wait-ms")?, idempotency_key: a.get("key").unwrap_or_default() })
}

/// `ClaimTask` for `claim` and `run`. A server waits at most 5 minutes in one claim (spec/board.md §6.1): while no task
/// is ready (`none-ready`) and `--wait-ms` is not up, claim again with the time left.
fn claim_waiting(c: &Client, req: pb::ClaimTaskRequest) -> Result<pb::ClaimTaskResponse, Fail> {
    let deadline = req.wait_ms.filter(|w| *w > 0).map(|w| Instant::now() + Duration::from_millis(w as u64));
    loop {
        let (asked, mut r) = (Instant::now(), req.clone());
        if let Some(d) = deadline {
            r.wait_ms = Some(d.saturating_duration_since(asked).as_millis().max(1) as i64);
        }
        match c.call(|mut s| async move { s.claim_task(r).await }) {
            Err(e) if e.code == "not-claimable" && e.reason == "none-ready" && deadline.is_some_and(|d| Instant::now() < d) => {
                // A server that answered at once (it waits less, or not at all) is not asked in a tight loop.
                let left = deadline.expect("checked").saturating_duration_since(Instant::now());
                std::thread::sleep(CLAIM_RETRY.saturating_sub(asked.elapsed()).min(left));
            }
            other => return other,
        }
    }
}

/// `claim <task> | claim --ready <channel|prefix/> [--label k[=v]]... [--wait-ms N] [--lease-ms N] [--key K]`.
fn claim(a: &Args) -> Result<Value, Fail> {
    a.only(&["ready", "label", "lease-ms", "wait-ms", "key"])?;
    let req = claim_request(a)?;
    let c = connect(a)?;
    Ok(claimed(&claim_waiting(&c, req)?))
}

fn phase_arg(p: &str) -> Result<pb::Phase, Fail> {
    match p.replace('-', "_").as_str() {
        "active" => Ok(pb::Phase::Active),
        "in_review" => Ok(pb::Phase::InReview),
        _ => Err(usage_err(format!("--phase {p}: active or in_review"))),
    }
}

/// `renew [<task>] [--claim-token T] [--lease-ms N] [--progress <text>] [--phase active|in_review]`.
fn renew(a: &Args) -> Result<Value, Fail> {
    a.only(&["claim-token", "lease-ms", "progress", "phase"])?;
    let task = task_arg(a, 0)?;
    let req = pb::RenewClaimRequest {
        claim_token: need_token(a, &task)?,
        task,
        lease_ms: lease(a)?,
        progress: a.get("progress"),
        phase: a.get("phase").map(|p| phase_arg(&p)).transpose()?.map(|p| p as i32).unwrap_or(0),
    };
    let c = connect(a)?;
    let r = c.call(|mut s| async move { s.renew_claim(req).await })?;
    Ok(obj!({ "header": header(&r.header), "claim": r.claim.as_ref().map(json::claim), "state": json::state(r.state) }))
}

/// `release [<task>] [--claim-token T] [--reason <text>] [--in-review]`: with `--in-review`, hand the work in.
fn release(a: &Args) -> Result<Value, Fail> {
    a.only(&["claim-token", "reason"])?;
    let task = task_arg(a, 0)?;
    let phase = if a.has("--in-review") { pb::Phase::InReview as i32 } else { 0 };
    let req = pb::ReleaseClaimRequest { claim_token: need_token(a, &task)?, task, reason: a.get("reason"), phase };
    let c = connect(a)?;
    let r = c.call(|mut s| async move { s.release_claim(req).await })?;
    Ok(obj!({ "header": header(&r.header), "task": r.task.as_ref().map(json::item) }))
}

/// `block [<task>] <text|-> [--claim-token T] [draft options] [--lease-ms N] [--key K]`: post an ask in the task's
/// thread and wait on its answer. With one positional, it is the text and the task is MASCC_BOARD_TASK.
fn block(a: &Args) -> Result<Value, Fail> {
    a.only(&["claim-token", "kind", "to", "label", "ref", "data", "title", "lease-ms", "key", "wait-ms"])?;
    let (task, text) = match a.pos.len() {
        1 => (super::env(ENV_TASK).ok_or_else(|| usage_err("block <task> <text|->: missing the task (or MASCC_BOARD_TASK)"))?, text_arg(a, 0)?),
        2 => (a.pos[0].clone(), text_arg(a, 1)?),
        _ => return Err(usage_err("block [<task>] <text|->")),
    };
    let wait_ms = a.num("wait-ms")?.filter(|w| *w > 0);
    let req = pb::BlockTaskRequest { claim_token: need_token(a, &task)?, task, ask: Some(draft(a, text)?), lease_ms: lease(a)?, idempotency_key: a.get("key").unwrap_or_default() };
    let c = connect(a)?;
    let r = c.call(|mut s| async move { s.block_task(req).await })?;
    let mut v = obj!({ "header": header(&r.header), "task": r.task.as_ref().map(json::item), "ask": r.ask.as_ref().map(json::item), "deliveries": r.deliveries.len() });
    if let (Some(ms), Some(t), Some(ask)) = (wait_ms, &r.task, &r.ask) {
        let from = r.header.as_ref().map(|h| h.cursor.clone()).unwrap_or_default();
        let answer = wait_answer(&c, &t.id, &ask.id, from, Duration::from_millis(ms as u64))?;
        v["answer"] = answer.as_ref().map(json::item).unwrap_or(Value::Null);
        v["waitedMs"] = ms.into();
    }
    Ok(v)
}

/// `block --wait-ms`: wait in the task's thread, after `from`, for an `answer` that replies to the ask, up to `wait`
/// (a server waits less in one call, §8.4: wait again with the time left). `None` when none came in time.
fn wait_answer(c: &Client, thread: &str, ask: &str, from: String, wait: Duration) -> Result<Option<pb::Item>, Fail> {
    let deadline = Instant::now() + wait;
    let mut cursor = (!from.is_empty()).then_some(from);
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Ok(None);
        }
        let filter = pb::EventFilter { threads: vec![thread.to_string()], kinds: vec!["answer".into()], ..Default::default() };
        let req = pb::WaitRequest { cursor: cursor.clone(), filter: Some(filter), timeout_ms: Some(left.as_millis().max(1) as i64), limit: None };
        let at = cursor.clone().unwrap_or_default();
        let r = c.call(|mut s| async move { s.wait(req).await }).map_err(|mut e| {
            // The ask is posted: blocking again would ask twice. Wait for its answer instead.
            if e.code == "unavailable" {
                e.next = format!("The ask {ask} is posted; wait for its answer: `mascc board wait --thread {thread} --kind answer --cursor {at}`.");
            }
            e
        })?;
        let found = r.events.into_iter().find_map(|e| match e.body {
            Some(pb::event::Body::Item(i)) if i.reply_to.as_deref() == Some(ask) => Some(i),
            _ => None,
        });
        if found.is_some() {
            return Ok(found);
        }
        cursor = Some(r.cursor);
    }
}

/// `unblock [<task>] [--claim-token T]`.
fn unblock(a: &Args) -> Result<Value, Fail> {
    a.only(&["claim-token"])?;
    let task = task_arg(a, 0)?;
    let req = pb::UnblockTaskRequest { claim_token: need_token(a, &task)?, task };
    let c = connect(a)?;
    let r = c.call(|mut s| async move { s.unblock_task(req).await })?;
    Ok(obj!({ "header": header(&r.header), "task": r.task.as_ref().map(json::item) }))
}

/// `complete|fail [<task>] [<result text|->] [--claim-token T] [--data ...]... [--ref ...]... [--if-revision R]`.
/// Without a token (and outside `run`) the owner or an actor with `assign` settles it.
fn settle(a: &Args, done: bool) -> Result<Value, Fail> {
    a.only(&["claim-token", "data", "ref", "if-revision"])?;
    let task = task_arg(a, 0)?;
    let text = if a.pos.len() > 1 { text_arg(a, 1)? } else { String::new() };
    let d = draft(a, String::new())?;
    let result = Some(pb::TaskResult { text, data: d.data, refs: d.refs });
    let (token, if_revision) = (token_arg(a, &task)?, a.num("if-revision")?);
    let c = connect(a)?;
    if done {
        let req = pb::CompleteTaskRequest { task, claim_token: token, result, if_revision };
        let r = c.call(|mut s| async move { s.complete_task(req).await })?;
        Ok(obj!({ "header": header(&r.header), "task": r.task.as_ref().map(json::item), "readied": r.readied }))
    } else {
        let req = pb::FailTaskRequest { task, claim_token: token, result, if_revision };
        let r = c.call(|mut s| async move { s.fail_task(req).await })?;
        Ok(obj!({ "header": header(&r.header), "task": r.task.as_ref().map(json::item) }))
    }
}

/// `cancel <task> [--reason <text>] [--if-revision R]`.
fn cancel(a: &Args) -> Result<Value, Fail> {
    a.only(&["reason", "if-revision"])?;
    let req = pb::CancelTaskRequest { task: a.pos(0, "the task")?, reason: a.get("reason"), if_revision: a.num("if-revision")? };
    let c = connect(a)?;
    let r = c.call(|mut s| async move { s.cancel_task(req).await })?;
    Ok(obj!({ "header": header(&r.header), "task": r.task.as_ref().map(json::item) }))
}

/// `assign <task> [--owner A] [--for A | --unpin] [--max-attempts N] [--if-revision R]`.
fn assign(a: &Args) -> Result<Value, Fail> {
    a.only(&["owner", "for", "max-attempts", "if-revision"])?;
    if a.has("--unpin") && a.get("for").is_some() {
        return Err(usage_err("--for and --unpin: one or the other"));
    }
    let req = pb::AssignTaskRequest {
        task: a.pos(0, "the task")?,
        owner: a.get("owner").map(|o| actor(&o)).transpose()?,
        pinned: a.get("for").map(|o| actor(&o)).transpose()?,
        unpin: a.has("--unpin"),
        max_attempts: a.num("max-attempts")?.map(|n| n as i32),
        if_revision: a.num("if-revision")?,
    };
    if req.owner.is_none() && req.pinned.is_none() && !req.unpin && req.max_attempts.is_none() {
        return Err(usage_err("assign: nothing to change (--owner, --for, --unpin, --max-attempts)"));
    }
    let c = connect(a)?;
    let r = c.call(|mut s| async move { s.assign_task(req).await })?;
    Ok(obj!({ "header": header(&r.header), "task": r.task.as_ref().map(json::item) }))
}

fn link_call(a: &Args, from_item: String, to_item: String, r#type: String) -> Result<Value, Fail> {
    let data = match a.get("data") {
        Some(d) => Some(json::to_struct(&serde_json::from_str::<Value>(&d).ok().filter(Value::is_object).ok_or_else(|| usage_err(format!("--data {d}: a JSON object")))?)),
        None => None,
    };
    let req = pb::LinkRequest { from_item, to_item, r#type, data, idempotency_key: a.get("key").unwrap_or_default() };
    let c = connect(a)?;
    let r = c.call(|mut s| async move { s.link(req).await })?;
    Ok(obj!({ "header": header(&r.header), "edge": r.edge.as_ref().map(json::edge), "existed": r.existed }))
}

/// `link <from> <to> <type> [--data <json object>] [--key K]`: an edge between two items (§2.5).
fn link(a: &Args) -> Result<Value, Fail> {
    a.only(&["data", "key"])?;
    link_call(a, a.pos(0, "the edge's from item")?, a.pos(1, "the edge's to item")?, a.pos(2, "the edge's type (blocks, parent, related, ...)")?)
}

/// `depend <task> --on <item> [--key K]`: the task waits on the item (`link <item> <task> blocks`, §6.7).
fn depend(a: &Args) -> Result<Value, Fail> {
    a.only(&["on", "key"])?;
    let on = a.get("on").ok_or_else(|| usage_err("depend <task> --on <item>"))?;
    link_call(a, on, a.pos(0, "the task")?, "blocks".into())
}

/// `unlink <edge> | unlink <from> <to> <type>`.
fn unlink(a: &Args) -> Result<Value, Fail> {
    a.only(&[])?;
    let which = match a.pos.as_slice() {
        [edge] => pb::unlink_request::Which::Edge(edge.clone()),
        [f, t, ty] => pb::unlink_request::Which::Ends(pb::PlannedEdge { from_item: f.clone(), to_item: t.clone(), r#type: ty.clone() }),
        _ => return Err(usage_err("unlink <edge>, or unlink <from> <to> <type>")),
    };
    let c = connect(a)?;
    let r = c.call(|mut s| async move { s.unlink(pb::UnlinkRequest { which: Some(which) }).await })?;
    Ok(obj!({ "header": header(&r.header) }))
}

// ---------------------------------------------------------------- run

/// The signal that interrupted `run` (SIGINT, SIGTERM, SIGHUP), or 0.
static INTERRUPTED: AtomicI32 = AtomicI32::new(0);

extern "C" fn on_signal(sig: libc::c_int) {
    INTERRUPTED.store(sig, Ordering::SeqCst);
}

/// `run [<task> | --ready <channel|prefix/>] [--label k[=v]]... [--wait-ms N] [--lease-ms N] [--renew-ms N] [--key K]
/// [--on-success done|in_review] -- <cmd>...` (§6.7): claim, run the command with MASCC_BOARD_TASK and MASCC_BOARD_TASK_TOKEN,
/// renew at a third of the lease while it runs, and settle by its exit code (with `--on-success in_review`, exit 0
/// hands the work in, §6.4). Exit: the command's status (0: completed, or handed in; else failed); 124 the claim
/// was lost (the command was stopped, nothing settled); 125 a board error; 2 wrong usage; 127 the command could not
/// be started (the claim released); 128+n interrupted by signal n (the command stopped, the claim released).
fn run_cmd(a: &Args, command: &[String], as_json: bool) -> i32 {
    let fail = |e: &Fail| {
        let code = report(e, as_json);
        if code == 2 {
            2
        } else {
            EXIT_BOARD
        }
    };
    if let Err(e) = a.only(&["ready", "label", "lease-ms", "wait-ms", "renew-ms", "key", "on-success"]) {
        return fail(&e);
    }
    let hand_in = match a.get("on-success").as_deref() {
        None | Some("done") => false,
        Some("in_review") => true,
        Some(v) => return fail(&usage_err(format!("--on-success {v}: done or in_review"))),
    };
    if command.is_empty() {
        return fail(&usage_err("run: the command goes after `--`: run [<task> | --ready <channel>] -- <cmd>..."));
    }
    let renew_ms = match a.num("renew-ms") {
        Ok(r) => r,
        Err(e) => return fail(&e),
    };
    let req = match claim_request(a) {
        Ok(r) => r,
        Err(e) => return fail(&e),
    };
    let c = match connect(a) {
        Ok(c) => c,
        Err(e) => return fail(&e),
    };
    let r = match claim_waiting(&c, req) {
        Ok(r) => r,
        Err(e) => return fail(&e),
    };
    let (Some(task), Some(cl)) = (r.task.clone(), r.claim.clone()) else {
        return fail(&pb::BoardError { code: "internal".into(), message: "the claim's answer has no task or no claim".into(), ..Default::default() });
    };
    let (id, token) = (task.id.clone(), cl.token);
    // The command's output goes on as it comes: to stdout, or with --json to stderr (stdout carries the answer).
    let say = |s: String| {
        if !as_json {
            eprintln!("mascc task: {s}");
        }
    };
    say(format!("claimed {} {id} ({}), token {token}", task.short_key, task.title));

    for sig in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
        // SAFETY: the handler only stores into an atomic.
        unsafe { libc::signal(sig, on_signal as extern "C" fn(libc::c_int) as libc::sighandler_t) };
    }
    let mut cmd = std::process::Command::new(&command[0]);
    cmd.args(&command[1..]).env(ENV_TASK, &id).env(ENV_TASK_KEY, &task.short_key).env(ENV_TOKEN, token.to_string());
    // The connection, for the command's own `mascc board` and `mascc task` calls.
    for (flag, var) in [("project", "MASCC_BOARD_PROJECT"), ("board", "MASCC_BOARD"), ("profile", "MASCC_BOARD_PROFILE"), ("server", "MASCC_BOARD_SERVER"), ("token", "MASCC_TOKEN"), ("ca", "MASCC_CA")] {
        if let Some(v) = a.get(flag) {
            cmd.env(var, v);
        }
    }
    // Its own process group: stopping it stops what it started, and the pipes close.
    std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
    cmd.stdin(std::process::Stdio::null()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped());
    // It runs for as long as the task: nothing but its stdio.
    super::child::stdio_only(&mut cmd);
    let mut child = match cmd.spawn() {
        Ok(ch) => ch,
        Err(e) => {
            let why = format!("cannot run {}: {e}", command[0]);
            let req = pb::ReleaseClaimRequest { task: id.clone(), claim_token: token, reason: Some(why.clone()), ..Default::default() };
            let released = c.call(|mut s| async move { s.release_claim(req).await });
            if as_json {
                println!("{}", obj!({ "task": id, "claim": json::claim(&cl), "started": false, "error": why, "released": released.is_ok() }));
            } else {
                eprintln!("mascc task: {why}; the claim is {}", if released.is_ok() { "released" } else { "not released" });
            }
            return 127;
        }
    };
    let tail: Arc<Mutex<VecDeque<String>>> = Arc::default();
    let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
    let mut readers = 0;
    for (pipe, to_stderr) in [(child.stdout.take().map(|p| Box::new(p) as Box<dyn std::io::Read + Send>), as_json), (child.stderr.take().map(|p| Box::new(p) as Box<dyn std::io::Read + Send>), true)] {
        let Some(pipe) = pipe else { continue };
        let (tail, done) = (tail.clone(), done_tx.clone());
        readers += 1;
        std::thread::spawn(move || {
            let mut r = std::io::BufReader::new(pipe);
            let mut line = Vec::new();
            while r.read_until(b'\n', &mut line).unwrap_or(0) > 0 {
                let _ = if to_stderr { std::io::stderr().write_all(&line) } else { std::io::stdout().write_all(&line).and_then(|_| std::io::stdout().flush()) };
                let mut t = tail.lock().unwrap();
                t.push_back(String::from_utf8_lossy(&line).trim_end_matches(['\n', '\r']).to_string());
                if t.len() > TAIL_LINES {
                    t.pop_front();
                }
                line.clear();
            }
            let _ = done.send(());
        });
    }
    drop(done_tx);

    // Renew at a third of the granted lease (or --renew-ms, if sooner): two renewals may fail before it runs out.
    let every = |lease_ms: i64| Duration::from_millis((lease_ms / 3).max(100).min(renew_ms.filter(|r| *r > 0).unwrap_or(i64::MAX)).max(10) as u64);
    // A renewal's deadline: no longer than the gap between renewals, nor than a third of the lease (a stuck call
    // must leave time for the next try), but a few seconds at least. Past it the renewal failed and is retried.
    let deadline = |interval: Duration, lease_ms: i64| interval.max(RENEW_DEADLINE_MIN).min(Duration::from_millis((lease_ms / 3).max(0) as u64));
    let mut interval = every(cl.lease_ms);
    let mut lease_ms = cl.lease_ms;
    let mut last_ok = Instant::now();
    // The first renewal at once declares the work active (§5.3).
    let mut next = Instant::now();
    let mut first = true;
    // The machine's sleep: `Instant` stops while it sleeps (a closed lid), the wall clock does not, and the board's
    // leases run by the wall clock. The two compared at each turn of the loop show a sleep longer than the time
    // between renewals; then renew at once, not when the paused timer says.
    let mut clocks = (Instant::now(), std::time::SystemTime::now());
    let status = loop {
        let now = (Instant::now(), std::time::SystemTime::now());
        if let Some(slept) = slept(now.0 - clocks.0, now.1.duration_since(clocks.1).unwrap_or_default(), interval) {
            say(format!("the machine slept for about {} s (the wall clock jumped past the monotonic one): renewing the claim at once", slept.as_secs()));
            next = now.0;
        }
        clocks = now;
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {}
            Err(e) => {
                stop(&mut child);
                return fail(&pb::BoardError { code: "internal".into(), message: format!("cannot wait for the command: {e}; it was stopped and nothing settled"), next: "Retry; the claim ends with its lease.".into(), ..Default::default() });
            }
        }
        let sig = INTERRUPTED.load(Ordering::SeqCst);
        if sig != 0 {
            say(format!("interrupted (signal {sig}): stopping the command and releasing the claim"));
            stop(&mut child);
            let req = pb::ReleaseClaimRequest { task: id.clone(), claim_token: token, reason: Some(format!("mascc task run was interrupted (signal {sig})")), ..Default::default() };
            let released = c.call(|mut s| async move { s.release_claim(req).await });
            if as_json {
                println!("{}", obj!({ "task": id, "claim": json::claim(&cl), "interrupted": sig, "released": released.is_ok() }));
            }
            return 128 + sig;
        }
        if Instant::now() >= next {
            let req = pb::RenewClaimRequest { task: id.clone(), claim_token: token, lease_ms: lease(a).ok().flatten(), progress: None, phase: if first { pb::Phase::Active as i32 } else { 0 } };
            match c.call_within(Some(deadline(interval, lease_ms)), |mut s| async move { s.renew_claim(req).await }) {
                Ok(r) => {
                    first = false;
                    last_ok = Instant::now();
                    if let Some(k) = r.claim {
                        lease_ms = k.lease_ms;
                        interval = every(k.lease_ms);
                    }
                }
                // A first renewal refused for its phase (the task was blocked or moved on already): renew without one.
                Err(e) if first && e.code == "wrong-state" => first = false,
                Err(e) if e.code == "claim-lost" || last_ok.elapsed() >= Duration::from_millis(lease_ms.max(0) as u64) => {
                    say("the claim is lost: stopping the command".to_string());
                    stop(&mut child);
                    return lost(&e, &id, as_json);
                }
                Err(e) => say(format!("renewal failed, retrying: {}: {}", e.code, e.message)),
            }
            next = Instant::now() + interval;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    // The output read to its end (a process it left behind may keep a pipe open: not waited for long).
    for _ in 0..readers {
        if done_rx.recv_timeout(Duration::from_secs(2)).is_err() {
            break;
        }
    }
    let code = std::os::unix::process::ExitStatusExt::signal(&status).map(|s| 128 + s).or(status.code()).unwrap_or(1);
    let lines: Vec<String> = tail.lock().unwrap().iter().cloned().collect();
    let mut text = lines.join("\n");
    if code != 0 {
        text = format!("exit status {code}{}{text}", if text.is_empty() { "" } else { "; the last lines of its output:\n" });
    }
    let text = last_bytes(&text, RESULT_BYTES);
    let result = Some(pb::TaskResult { text, data: vec![], refs: vec![] });
    if code == 0 && hand_in {
        // Handed in (board.md §6.4): the claim ends, the task waits in in_review for a check to settle it.
        let req = pb::ReleaseClaimRequest { task: id.clone(), claim_token: token, reason: result.as_ref().map(|r| last_bytes(&r.text, PROGRESS_BYTES)).filter(|t| !t.is_empty()), phase: pb::Phase::InReview as i32 };
        return match c.call(|mut s| async move { s.release_claim(req).await }) {
            Ok(r) => {
                if as_json {
                    println!("{}", obj!({ "header": header(&r.header), "task": r.task.as_ref().map(json::item), "claim": json::claim(&cl), "exit": code, "readied": [] }));
                } else {
                    say(format!("{id} in_review, handed in for a check to settle it (the command exited 0)"));
                }
                0
            }
            Err(e) if e.code == "claim-lost" => lost(&e, &id, as_json),
            Err(e) => fail(&e),
        };
    }
    let settled = if code == 0 {
        let req = pb::CompleteTaskRequest { task: id.clone(), claim_token: Some(token), result, if_revision: None };
        c.call(|mut s| async move { s.complete_task(req).await }).map(|r| (r.header, r.task, r.readied))
    } else {
        let req = pb::FailTaskRequest { task: id.clone(), claim_token: Some(token), result, if_revision: None };
        c.call(|mut s| async move { s.fail_task(req).await }).map(|r| (r.header, r.task, vec![]))
    };
    match settled {
        Ok((h, t, readied)) => {
            if as_json {
                println!("{}", obj!({ "header": header(&h), "task": t.as_ref().map(json::item), "claim": json::claim(&cl), "exit": code, "readied": readied }));
            } else {
                say(format!("{id} {} (the command exited {code})", if code == 0 { "done" } else { "failed" }));
            }
            code
        }
        Err(e) if e.code == "claim-lost" => lost(&e, &id, as_json),
        Err(e) => fail(&e),
    }
}

fn lost(e: &Fail, id: &str, as_json: bool) -> i32 {
    report(&pb::BoardError { message: format!("{id}: {}", e.message), ..e.clone() }, as_json);
    EXIT_LOST
}

/// Stop the command's process group: SIGTERM, then SIGKILL after [`KILL_AFTER`].
fn stop(child: &mut std::process::Child) {
    let group = child.id() as libc::pid_t;
    // SAFETY: signals to the child's own process group (process_group(0) made it its leader).
    unsafe { libc::kill(-group, libc::SIGTERM) };
    let until = Instant::now() + KILL_AFTER;
    while Instant::now() < until {
        if !matches!(child.try_wait(), Ok(None)) {
            // The leader is gone: whatever is left of its group goes too.
            unsafe { libc::kill(-group, libc::SIGKILL) };
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    unsafe { libc::kill(-group, libc::SIGKILL) };
    let _ = child.wait();
}

/// The last `max` bytes of `s`, cut at a character boundary.
fn last_bytes(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut from = s.len() - max;
    while !s.is_char_boundary(from) {
        from += 1;
    }
    s[from..].to_string()
}

// ---------------------------------------------------------------- human output

fn who(a: Option<&Value>) -> String {
    a.map(|a| {
        let p = a.get("principal").and_then(Value::as_str).unwrap_or("");
        match a.get("profile").and_then(Value::as_str) {
            Some(prof) => format!("{prof} via {p}"),
            None => p.to_string(),
        }
    })
    .unwrap_or_default()
}

/// `<key> <id> <state>: <title> (owner ..., holder ...)`, one line; from a server without short keys
/// `<id> <state> <channel>: <title> ...`.
fn task_line(i: &Value) -> String {
    let t = &i["task"];
    let mut state = t["state"].as_str().unwrap_or("").to_string();
    if state == "open" {
        state = if t["ready"].as_bool().unwrap_or(false) { "ready".into() } else { "waiting".into() };
    }
    let mut extra = vec![];
    if let Some(o) = t.get("owner") {
        extra.push(format!("owner {}", who(Some(o))));
    }
    if let Some(h) = t.get("holder") {
        extra.push(format!("holder {}", who(Some(h))));
    }
    if let Some(p) = t.get("pinned") {
        extra.push(format!("for {}", who(Some(p))));
    }
    let extra = if extra.is_empty() { String::new() } else { format!(" ({})", extra.join(", ")) };
    let (id, title) = (i["id"].as_str().unwrap_or(""), i["title"].as_str().unwrap_or(""));
    match i["shortKey"].as_str() {
        Some(key) => format!("{key} {id} {state}: {title}{extra}\n"),
        None => format!("{id} {state} {}: {title}{extra}\n", i["channel"].as_str().unwrap_or("")),
    }
}

fn human(cmd: &str, v: &Value) -> String {
    let arr = |k: &str| v.get(k).and_then(Value::as_array).cloned().unwrap_or_default();
    let one = || v.get("task").map(task_line).unwrap_or_default();
    match cmd {
        "list" | "ready" => {
            let mut s: String = arr("tasks").iter().map(task_line).collect();
            if v["more"].as_bool().unwrap_or(false) {
                s += "# more: page with --before\n";
            }
            s
        }
        "plan" => {
            let ids = v["ids"].as_object().cloned().unwrap_or_default();
            ids.iter().map(|(k, id)| format!("{k} {}\n", id.as_str().unwrap_or(""))).collect::<String>() + &format!("# {} tasks, {} edges\n", arr("tasks").len(), arr("edges").len())
        }
        "claim" => {
            let c = &v["claim"];
            format!(
                "{}# token {} (lease {} s, renew after {} s)\n",
                one(),
                c["token"].as_i64().unwrap_or(0),
                c["leaseMs"].as_i64().unwrap_or(0) / 1000,
                c["renewAfterMs"].as_i64().unwrap_or(0) / 1000
            )
        }
        "renew" => format!("{} (lease {} s, renew after {} s)\n", v["state"].as_str().unwrap_or(""), v["claim"]["leaseMs"].as_i64().unwrap_or(0) / 1000, v["claim"]["renewAfterMs"].as_i64().unwrap_or(0) / 1000),
        // Only the items after `--since`: the task's line, not its text again.
        "get" if v.get("since").is_some() => one() + &arr("items").iter().map(super::item_block).collect::<String>(),
        "get" => {
            let mut s = one();
            let t = &v["task"];
            if let Some(text) = t["text"].as_str() {
                s += &format!("{text}\n");
            }
            if let Some(p) = t["task"]["progress"].as_str() {
                s += &format!("progress: {p}\n");
            }
            if let Some(r) = t["task"]["result"]["text"].as_str() {
                s += &format!("result: {r}\n");
            }
            // The thread's items after its root: the task's text is printed once, above.
            let id = t["id"].as_str().unwrap_or("");
            s + &arr("items").iter().filter(|i| i["id"].as_str() != Some(id)).map(super::item_block).collect::<String>()
        }
        "block" => {
            let mut s = one();
            if let Some(ask) = v.get("ask") {
                s += &super::item_block(ask);
            }
            match v.get("answer") {
                Some(Value::Null) => s += &format!("# no answer within {} ms; the task stays input_required\n", v["waitedMs"].as_i64().unwrap_or(0)),
                Some(answer) => s += &super::item_block(answer),
                None => {}
            }
            s
        }
        "link" | "depend" => {
            let e = &v["edge"];
            format!("{} {} -{}-> {}{}\n", e["id"].as_str().unwrap_or(""), e["fromItem"].as_str().unwrap_or(""), e["type"].as_str().unwrap_or(""), e["toItem"].as_str().unwrap_or(""), if v["existed"].as_bool().unwrap_or(false) { " (existed)" } else { "" })
        }
        "unlink" => "unlinked\n".into(),
        "complete" => {
            let r = arr("readied");
            one() + &if r.is_empty() { String::new() } else { format!("# readied {}\n", r.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(" ")) }
        }
        _ => one(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_wall_clock_jump_past_the_interval_is_a_sleep() {
        let (s, i) = (Duration::from_secs, Duration::from_secs(600));
        assert_eq!(slept(s(0), s(1800), i), Some(s(1800)), "a lid closed for 30 minutes");
        assert_eq!(slept(s(5), s(6), i), None, "a turn of the loop");
        assert_eq!(slept(s(5), s(0), i), None, "the clock set back");
        assert_eq!(slept(s(1), s(500), i), None, "shorter than the interval: the timer still renews in time");
    }

    #[test]
    fn last_bytes_cuts_at_a_char_boundary() {
        assert_eq!(last_bytes("abc", 5), "abc");
        assert_eq!(last_bytes("abcdef", 3), "def");
        assert_eq!(last_bytes("aé", 1), "");
        assert_eq!(last_bytes("aéb", 2), "b");
    }

    #[test]
    fn plan_tasks_from_json() {
        let t = planned(0, &obj!({"key": "a", "title": "A", "for": "fx via ada", "needs": "b", "scope": ["src/"], "acceptance": {"text": "ok", "command": "make"}, "maxAttempts": 2, "labels": {"x": "1"}})).unwrap();
        let d = t.task.unwrap();
        assert_eq!((t.key.as_str(), d.title.as_str(), d.needs, d.scope, d.max_attempts), ("a", "A", vec!["b".to_string()], vec!["src/".to_string()], Some(2)));
        assert_eq!(d.pinned.unwrap().profile, "fx");
        assert_eq!(d.acceptance.unwrap().command.as_deref(), Some("make"));
        assert!(planned(1, &obj!({"title": "no key"})).unwrap_err().message.contains("tasks[1]"));
    }

    #[test]
    fn states_by_name() {
        assert_eq!(state_arg("in-review").unwrap(), pb::TaskState::InReview);
        assert_eq!(state_arg("done").unwrap(), pb::TaskState::Done);
        assert!(state_arg("unspecified").is_err());
    }
}
