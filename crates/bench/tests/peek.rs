//! The warn+uncommitted condition and --revise, with a scripted agent through mascc's real
//! hooks and the `mascc` on the agents' PATH: the feature follows the peek sentence of its warnings (a look: no
//! dependency), builds on the disruptor's unlanded helper its warnings show, is told when the disruptor revises it, and
//! its landing waits for the disruptor's. And
//! the same without `mascc diff --uncommitted`: the feature builds on the code its warnings show.
//! Drives this workspace's target/release/mascc (`cargo build --release` first).

#![allow(clippy::regex_creation_in_loops)] // scripted agents: clarity over speed

use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use mascc_bench::live::{live_condition, live_run, live_workload, prompt, AgentCall, LiveConfig};
use mascc_bench::live_agent::AgentRun;
use mascc_bench::live_report::{headline_summary, to_markdown};
use mascc_bench::sim::{self, Reaction, Run, RunConfig};
use mascc_bench::workload::{generate_long, renamed, renamed_again, Change, LongParams, Task, TaskKind, WorkloadParams};
use regex::Regex;
use serde_json::{json, Value};

static RUNS: Mutex<()> = Mutex::new(());
static SEQ: AtomicU64 = AtomicU64::new(0);

const LONG: LongParams = LongParams { features: 1, feature_modules: 3, disruptors: 1, revise: Some(1.0) };

fn cfg(name: &str) -> LiveConfig {
    LiveConfig {
        long_workload: true,
        long: LONG,
        skew: 0.0,
        tasks: 0,
        agents: 2,
        model: "fake".into(),
        budget_usd: 0.0,
        timeout_ms: 60_000,
        keep: true,
        reads: "read-set".into(),
        ..LiveConfig::new(live_condition(name).unwrap())
    }
}

fn now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis() as f64
}

/// The hook as the agent's harness runs it: in the agent's environment, so with the PATH the bench gives the agent (the
/// `mascc` wrapper first, warn+uncommitted), which is how `warn.commands auto` knows the agent can run the read commands.
fn hook(c: &AgentCall, payload: &Value) -> Option<String> {
    let path = std::env::var("PATH").unwrap_or_default();
    let path = c.cfg.path_prefix.as_ref().map_or(path.clone(), |p| format!("{}:{path}", p.display()));
    let mut child = Command::new(c.cfg.bin.clone().unwrap_or_else(sim::default_bin))
        .arg("hook")
        .env("PATH", path)
        .current_dir(c.wt)
        .env("MASCC_HOME", c.home)
        .env("MASCC_DAEMON", "off")
        .env("MASCC_TASK", format!("task-{}", c.task.id))
        .env("MASCC_AGENT", format!("t{}", c.task.id))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(payload.to_string().as_bytes()).unwrap();
    let out = child.wait_with_output().unwrap();
    serde_json::from_slice::<Value>(&out.stdout).ok()?["hookSpecificOutput"]["additionalContext"].as_str().map(str::to_string)
}

/// How to call the helper as `src` defines it: `h0.h0(x)`, `h0.h0(x, scale=1)`, `h0.h0_v3(x)`, `h0.h0(x)[0]`, `h0.h0(x)["value"]`.
fn call_of(src: &str, h: &str) -> String {
    let def = Regex::new(&format!(r"def ({h}\w*)\(([^)]*)\)")).unwrap().captures(src).unwrap();
    let params: Vec<String> = def[2].split(',').map(|x| x.trim().to_string()).filter(|x| !x.is_empty()).collect();
    let tail = if src.contains("return {\"value\"") {
        "[\"value\"]"
    } else if Regex::new(r"return \(.*, x\)").unwrap().is_match(src) {
        "[0]"
    } else {
        ""
    };
    let mut args = vec!["x".to_string()];
    args.extend(params.iter().skip(1).map(|p| format!("{p}=1")));
    format!("{h}.{}({}){tail}", &def[1], args.join(", "))
}

fn first(src: &str, t: &Task) -> String {
    let h = &t.target;
    let ret = Regex::new(r"(?m)return (.*)$").unwrap();
    match t.change {
        Some(Change::Param) => ret.replace(&src.replace(&format!("def {h}(x):"), &format!("def {h}(x, scale):")), "return ($1) * scale").into_owned(),
        Some(Change::Rename) => src.replace(&format!("def {h}("), &format!("def {}(", renamed(h))),
        _ => ret.replace(src, "return ($1, x)").into_owned(),
    }
}

fn second(src: &str, t: &Task) -> String {
    let h = &t.target;
    match t.change {
        Some(Change::Param) => src.replace("scale", "factor"),
        Some(Change::Rename) => src.replace(&format!("def {}(", renamed(h)), &format!("def {}(", renamed_again(h))),
        _ => Regex::new(r"(?m)return \((.*), x\)$").unwrap().replace(src, "return {\"value\": $1, \"x\": x}").into_owned(),
    }
}

#[derive(Default, Clone, Debug)]
struct Seen {
    task: usize,
    notes: Vec<String>,
    peeks: Vec<String>,
    second_write: Option<f64>,
    changed_again: Option<f64>,
    /// When the feature changed its calls of the helper, and to what.
    follows: Vec<(f64, String)>,
}

/// The helper's code as a warning's `Now:` and `Returns:` lines show it (the last warning that shows it), or None.
fn shown_helper(notes: &[String], h: &str) -> Option<String> {
    let now_re = Regex::new(&format!(r"\n {{2}}Now: `(def {h}\w*\([^)]*\))`")).unwrap();
    let ret_re = Regex::new(r"\n {2}Returns: `([^`]*)`").unwrap();
    for n in notes.iter().rev() {
        // Split before each "\n- [" (one warning each).
        let mut parts: Vec<String> = Vec::new();
        for (i, p) in n.split("\n- [").enumerate() {
            parts.push(if i == 0 { p.to_string() } else { format!("- [{p}") });
        }
        for w in parts {
            let Some(now) = now_re.captures(&w) else { continue };
            let ret = ret_re.captures(&w).map(|r| r[1].split("; ").last().unwrap_or("").to_string()).unwrap_or_else(|| "return x".into());
            return Some(format!("{}:\n    {ret}\n", &now[1]));
        }
    }
    None
}

/// The two agents' steps that the other waits for, so that the run takes the same course on a loaded machine: the
/// disruptor revises its helper only once the feature has built on the first version (else the feature can learn
/// the second one from an ordinary warning while it builds, and is never told "changed again"), and finishes only once
/// the feature's landing is waiting for it (else it can land first, and the feature's landing waits for nothing).
#[derive(Default)]
struct Steps {
    built: Mutex<bool>,
    cv: Condvar,
}

impl Steps {
    fn built(&self) {
        *self.built.lock().unwrap() = true;
        self.cv.notify_all();
    }

    /// Wait for the feature to have built (at most `limit`: a feature that never gets there fails the test's checks).
    fn wait_built(&self, limit: Duration) {
        let g = self.built.lock().unwrap();
        let _ = self.cv.wait_timeout_while(g, limit, |b| !*b).unwrap();
    }
}

/// Has a landing been deferred in this run (the feature's, waiting for the disruptor's)?
fn a_landing_deferred(c: &AgentCall) -> bool {
    let o = Command::new(c.cfg.bin.clone().unwrap_or_else(sim::default_bin))
        .args(["events", "--kinds", "deferred"])
        .current_dir(c.wt)
        .env("MASCC_HOME", c.home)
        .env("MASCC_DAEMON", "off")
        .stderr(Stdio::null())
        .output()
        .unwrap();
    !String::from_utf8_lossy(&o.stdout).trim().is_empty()
}

fn changed_again(n: &str) -> bool {
    Regex::new(r"changed \S+ again since mascc showed it to you").unwrap().is_match(n)
}

/// The scripted agent (peek.test.ts peekAgent): 'command' runs `mascc diff --uncommitted` when a warning names it;
/// 'warning' writes its calls for the code the warning shows.
fn peek_agent(c: &AgentCall, seen: &Mutex<Vec<Seen>>, steps: &Steps, command_mode: bool) -> AgentRun {
    let t = c.task;
    let session = format!("fake-t{}-{}", t.id, c.attempt);
    let me = Mutex::new(Seen { task: t.id, ..Seen::default() });
    let file = |rel: &str| c.wt.join(rel);
    let tool = |name: &str, input: Value, act: &dyn Fn(), response: &dyn Fn() -> Value| {
        let id = format!("toolu_peek_{}", SEQ.fetch_add(1, Ordering::Relaxed) + 1);
        let base = json!({"session_id": session, "cwd": c.wt, "tool_name": name, "tool_input": input, "tool_use_id": id, "prompt_id": format!("p_{session}")});
        let mut pre = base.clone();
        pre["hook_event_name"] = json!("PreToolUse");
        let a = hook(c, &pre);
        act();
        let mut post = base.clone();
        post["hook_event_name"] = json!("PostToolUse");
        post["tool_response"] = response();
        post["duration_ms"] = json!(1);
        let b = hook(c, &post);
        for x in [a, b].into_iter().flatten() {
            let mut m = me.lock().unwrap();
            if changed_again(&x) && m.changed_again.is_none() {
                m.changed_again = Some(now());
            }
            m.notes.push(x);
        }
    };
    let read = |rel: &str| -> String {
        let abs = file(rel);
        let content = fs::read_to_string(&abs).unwrap();
        let n = content.split('\n').count() - 1;
        tool("Read", json!({"file_path": abs}), &|| {}, &|| json!({"type": "text", "file": {"filePath": abs, "content": content, "startLine": 1, "numLines": n, "totalLines": n}}));
        content
    };
    let edit = |rel: &str, to: &str| {
        let abs = file(rel);
        let from = fs::read_to_string(&abs).unwrap();
        if from == to {
            return;
        }
        tool("Edit", json!({"file_path": abs, "old_string": from, "new_string": to}), &|| fs::write(&abs, to).unwrap(), &|| {
            json!({"filePath": abs, "oldString": from, "newString": to, "originalFile": from, "replaceAll": false, "userModified": false})
        });
    };
    let peek = |target: &str| -> String {
        let out = Mutex::new(String::new());
        let command = format!("mascc diff --uncommitted {target}");
        tool(
            "Bash",
            json!({"command": command}),
            &|| {
                let prefix = c.cfg.path_prefix.as_ref().expect("the harness put mascc on the PATH");
                assert!(prefix.join("mascc").exists());
                let o = Command::new("sh")
                    .args(["-c", &command])
                    .current_dir(c.wt)
                    .env("PATH", format!("{}:{}", prefix.display(), std::env::var("PATH").unwrap()))
                    .env("MASCC_HOME", c.home)
                    .output()
                    .unwrap();
                *out.lock().unwrap() = String::from_utf8_lossy(&o.stdout).into_owned();
            },
            &|| json!({"stdout": *out.lock().unwrap(), "stderr": "", "interrupted": false}),
        );
        let o = out.into_inner().unwrap();
        me.lock().unwrap().peeks.push(o.clone());
        o
    };
    let h = t.target.clone();
    let modules = || -> Vec<String> {
        let re = Regex::new(r"^m\d+\.py$").unwrap();
        let mut v: Vec<String> = fs::read_dir(file("pkg")).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).filter(|f| re.is_match(f)).map(|f| format!("pkg/{f}")).collect();
        v.sort();
        v
    };
    let calls_in = |helper_text: &str| {
        let call = call_of(helper_text, &h);
        let re = Regex::new(&format!(r#"{h}\.{h}\w*\([^)]*\)(?:\[0\]|\["value"\])?"#)).unwrap();
        for rel in modules() {
            let s = fs::read_to_string(file(&rel)).unwrap();
            edit(&rel, &re.replace_all(&s, regex::NoExpand(&call)));
        }
    };
    let sleep = |ms: u64| std::thread::sleep(Duration::from_millis(ms));
    hook(c, &json!({"hook_event_name": "SessionStart", "session_id": session, "cwd": c.wt, "source": "startup"}));
    if t.kind == TaskKind::Disruptor {
        let v1 = first(&read(&format!("pkg/{h}.py")), t);
        sleep(200);
        edit(&format!("pkg/{h}.py"), &v1);
        calls_in(&v1);
        if t.revise {
            steps.wait_built(Duration::from_secs(120));
            let v2 = second(&v1, t);
            me.lock().unwrap().second_write = Some(now());
            edit(&format!("pkg/{h}.py"), &v2);
            calls_in(&v2);
        }
        // Finish after the feature's landing is deferred, so that it waits for this one (live.ts: a 2.5 s sleep).
        let until = Instant::now() + Duration::from_secs(120);
        while !a_landing_deferred(c) && Instant::now() < until {
            sleep(200);
        }
    } else {
        let call = Mutex::new(call_of(&read(&format!("pkg/{h}.py")), &h));
        let looked = Mutex::new(0usize);
        let peek_re = Regex::new(r"`mascc diff --uncommitted (\S+)`").unwrap();
        let follow = || {
            let code: String;
            let notes = me.lock().unwrap().notes.clone();
            if command_mode {
                let named: Vec<String> = notes
                    .iter()
                    .filter_map(|n| peek_re.captures(n).map(|m| m[1].to_string()))
                    .filter(|x| *x == format!("pkg/{h}.py") || x.starts_with(&h) || x.starts_with(&format!("pkg/{h}.py:")))
                    .collect();
                if named.len() <= *looked.lock().unwrap() {
                    return;
                }
                *looked.lock().unwrap() = named.len();
                code = peek(named.last().unwrap())
                    .split('\n')
                    .filter(|l| (l.starts_with('+') || l.starts_with(' ')) && !l.starts_with("+++"))
                    .map(|l| l[1..].to_string())
                    .collect::<Vec<_>>()
                    .join("\n");
            } else {
                if notes.len() <= *looked.lock().unwrap() {
                    return;
                }
                *looked.lock().unwrap() = notes.len();
                let Some(shown) = shown_helper(&notes, &h) else { return };
                if call_of(&shown, &h) == *call.lock().unwrap() {
                    return;
                }
                code = shown;
            }
            if !Regex::new(&format!(r"(?m)^def {h}")).unwrap().is_match(&code) {
                return;
            }
            let new_call = call_of(&code, &h);
            *call.lock().unwrap() = new_call.clone();
            me.lock().unwrap().follows.push((now(), new_call));
            let re = Regex::new(&format!(r"(def feat{}_\d+\(x\):\n    return )[^\n]*?( \* 2 \+ \d+)", t.id)).unwrap();
            for rel in modules() {
                let s = fs::read_to_string(file(&rel)).unwrap();
                let cl = call.lock().unwrap().clone();
                edit(&rel, &re.replace_all(&s, |m: &regex::Captures| format!("{}{cl}{}", &m[1], &m[2])));
            }
        };
        for a in t.modules.clone().unwrap_or_default() {
            follow();
            let rel = format!("pkg/m{a}.py");
            let cl = call.lock().unwrap().clone();
            edit(&rel, &format!("{}\n\ndef feat{}_{a}(x):\n    return {cl} * 2 + {}\n", read(&rel), t.id, t.salt % 9 + 1));
            let trel = format!("tests/test_m{a}.py");
            edit(&trel, &format!("{}\n\ndef test_feat{}_{a}():\n    assert isinstance(m{a}.feat{}_{a}(1), int)\n", read(&trel), t.id, t.id));
            sleep(300);
        }
        steps.built();
        // Until told that the helper changed again (a minute at most: the disruptor revises it once this is built).
        let until = Instant::now() + Duration::from_secs(60);
        while Instant::now() < until {
            if me.lock().unwrap().notes.iter().any(|n| changed_again(n)) {
                break;
            }
            read(&format!("pkg/{h}.py"));
            follow();
            sleep(100);
        }
        follow();
    }
    seen.lock().unwrap().push(me.into_inner().unwrap());
    AgentRun {
        task: t.id as i64,
        attempt: c.attempt,
        kind: c.kind,
        exit: Some(0),
        cost_usd: Some(0.01),
        input_tokens: 10.0,
        cache_read_tokens: 100.0,
        cache_creation_tokens: 5.0,
        output_tokens: 20.0,
        turns: Some(3.0),
        ..AgentRun::default()
    }
}

fn logs(r: &Value) -> String {
    r["log"].as_array().unwrap().iter().map(|l| l.as_str().unwrap().to_string()).collect::<Vec<_>>().join("\n")
}

fn cleanup(r: &Value) {
    let _ = fs::remove_dir_all(r["repo"].as_str().unwrap());
}

// The feature looks at the unlanded helper with `mascc diff --uncommitted` (looking is not depending: no dependency of
// its own), builds on the code its warnings show (that dependency), is told when it is revised, and lands after it.
#[test]
fn warn_uncommitted_peeks_depends_is_told_and_lands_after() {
    let _g = RUNS.lock().unwrap_or_else(|e| e.into_inner());
    let (seen, steps) = (Mutex::new(Vec::new()), Steps::default());
    let r = live_run(&cfg("warn+uncommitted"), &|c| peek_agent(c, &seen, &steps, true)).unwrap();
    let seen = seen.into_inner().unwrap();
    assert_eq!(r["condition"], json!("warn+uncommitted"));
    assert_eq!(r["pairs"][0]["revised"], json!(true));
    let feature: Vec<&String> = seen.iter().filter(|s| s.task == 0).flat_map(|s| s.notes.iter()).collect();
    assert!(feature.iter().any(|n| n.contains("See their current code: `mascc diff --uncommitted ")), "{feature:?}");
    assert!(seen.iter().filter(|s| s.task == 0).flat_map(|s| s.peeks.iter()).any(|o| o.contains("other work changes it")), "peek showed the disruptor's code");
    assert!(feature.iter().any(|n| changed_again(n)), "told about the revision");
    let k = &r["uncommitted"];
    assert!(k["reads"].as_f64().unwrap() >= 2.0 && k["perTask"]["0"].as_f64().unwrap_or(0.0) >= 2.0, "{k}");
    assert!(k["dependencies"].as_f64().unwrap() >= 1.0 && k["dependenciesBySource"]["warning"].as_f64().unwrap() >= 1.0, "{k}");
    assert_eq!(k["dependenciesBySource"]["command"], json!(0), "a look is no dependency: {k}");
    assert_eq!((k["warnedChanged"].clone(), k["warnedDropped"].clone()), (json!(1), json!(0)));
    let waits = k["waits"].as_array().unwrap();
    assert_eq!(waits.len(), 1, "{k}\n{}", logs(&r));
    assert_eq!(waits[0]["task"], json!(0));
    assert_eq!(waits[0]["outcome"], json!("landed"), "{}\n{}", r["rejectionDetails"], logs(&r));
    // The wait comes from the code the warnings showed (the look adds nothing).
    assert!(Regex::new(r"^waiting for \S+ .*to land").unwrap().is_match(waits[0]["reason"].as_str().unwrap()), "{}", waits[0]["reason"]);
    assert!(waits[0]["ms"].as_f64().unwrap() > 0.0);
    assert_eq!((r["broken"].clone(), r["rejections"].clone()), (json!(0), json!(0)), "{}", logs(&r));
    assert_eq!(r["metrics"]["allCorrect"], json!(true), "{}\n{}", r["goals"], logs(&r));
    let s = &headline_summary(std::slice::from_ref(&r))[0];
    assert_eq!(s.measure("peerWaitsCommand").median, Some(0.0));
    assert_eq!(s.measure("depsCommand").median, k["dependenciesBySource"]["command"].as_f64());
    assert_eq!(s.measure("depsWarning").median, k["dependenciesBySource"]["warning"].as_f64());
    assert_eq!(s.measure("warnedChanged").median, Some(1.0));
    assert!(s.measure("uncommittedReadsPerTask").median.unwrap() > 0.0);
    assert!(to_markdown(std::slice::from_ref(&r), &[("model".into(), "fake".into())])
        .contains("| uncommittedReadsPerTask | depsCommand | depsWarning | peerWaitsCommand | peerWaitsWarning | peerWaitS | warnedChanged | warnedDropped |"));
    cleanup(&r);
}

// TS: 'warn+uncommitted, --revise, no `mascc diff --uncommitted`: the feature builds on the code its warnings show, follows the revision at once, and lands after the disruptor'
#[test]
fn warn_uncommitted_builds_on_the_code_its_warnings_show() {
    let _g = RUNS.lock().unwrap_or_else(|e| e.into_inner());
    let (seen, steps) = (Mutex::new(Vec::new()), Steps::default());
    let r = live_run(&cfg("warn+uncommitted"), &|c| peek_agent(c, &seen, &steps, false)).unwrap();
    let seen = seen.into_inner().unwrap();
    let p = &r["pairs"][0];
    assert_eq!(p["revised"], json!(true));
    let feature = p["feature"].as_u64().unwrap() as usize;
    let disruptor = p["disruptor"].as_u64().unwrap() as usize;
    let runs: Vec<&Seen> = seen.iter().filter(|s| s.task == feature).collect();
    assert_eq!(runs.len(), 1, "the feature ran once: no redo, no repair");
    assert!(runs.iter().all(|s| s.peeks.is_empty()));
    let k = &r["uncommitted"];
    assert_eq!(k["reads"], json!(0), "{k}");
    assert!(k["warningReads"].as_f64().unwrap() >= 2.0, "{k}");
    assert!(k["dependenciesBySource"]["warning"].as_f64().unwrap() >= 1.0, "{k}");
    assert_eq!(k["dependenciesBySource"]["command"], json!(0));
    let d = seen.iter().find(|s| s.task == disruptor).unwrap();
    let f = runs[0];
    let (sw, ca) = (d.second_write.unwrap(), f.changed_again.unwrap_or_else(|| panic!("changed again: {:#?}", f.notes)));
    // The fix: the first time the feature called the helper as it calls it at the end (the second version's call). It
    // follows the first warning that shows the second version: mostly "changed again", but the hook that queues that
    // one can also deliver an ordinary warning that shows the new code (a stale read of h0, from the same write), and
    // "changed again" then comes at the next call when `warn.max_per_delivery` is full (the disruptor's own edits
    // queue more of them on a loaded machine).
    let last = &f.follows.last().unwrap_or_else(|| panic!("no fix: {:#?}", f.notes)).1;
    let fix = f.follows.iter().find(|(_, c)| c == last).unwrap().0;
    assert!(sw < ca && sw < fix, "{sw} {ca} {fix}: {:#?}", f.notes);
    let again = f.notes.iter().find(|n| changed_again(n)).unwrap();
    assert!(Regex::new(r"\n {2}Now: `def h\d").unwrap().is_match(again), "{again}");
    let waits = k["waits"].as_array().unwrap();
    assert_eq!(waits.len(), 1, "{k}\n{}", logs(&r));
    assert_eq!(waits[0]["task"], json!(feature));
    assert_eq!(waits[0]["source"], json!("warning"));
    assert!(Regex::new(r"^waiting for t?\S+ .*to land").unwrap().is_match(waits[0]["reason"].as_str().unwrap()));
    assert_eq!(waits[0]["outcome"], json!("landed"), "{}\n{}", r["rejectionDetails"], logs(&r));
    let integrations = r["integrations"].as_array().unwrap();
    let landed: Vec<Value> = integrations.iter().filter(|i| i["outcome"] == json!("landed")).map(|i| i["task"].clone()).collect();
    assert_eq!(landed, [json!(disruptor), json!(feature)]);
    assert!(integrations.iter().all(|i| i["outcome"] == json!("landed") || i["outcome"] == json!("queue")), "no broken or rejected landing");
    assert_eq!((r["broken"].clone(), r["rejections"].clone()), (json!(0), json!(0)), "{}", logs(&r));
    assert_eq!(r["metrics"]["allCorrect"], json!(true), "{}\n{}", r["goals"], logs(&r));
    assert_eq!(k["warnedChanged"], json!(1));
    let s = &headline_summary(std::slice::from_ref(&r))[0];
    assert_eq!(s.measure("peerWaitsWarning").median, Some(1.0));
    assert_eq!(s.measure("peerWaitsCommand").median, Some(0.0));
    cleanup(&r);
}

// TS: 'the old conditions are unchanged: no peek sentence, no command, warn.uncommitted false; --revise 0 is the workload as before'
#[test]
fn the_old_conditions_are_unchanged() {
    assert!(sim::condition("warn+uncommitted").is_none(), "live only: replay has no agents to peek");
    let wc = live_condition("warn+check").unwrap();
    assert!(wc.notify && wc.si_gate && !wc.ci_checks && !wc.leases && !wc.uncommitted && wc.sync.is_none());
    for name in ["warn", "warn+check", "warn+uncommitted"] {
        let mut run = Run::new(RunConfig::new(WorkloadParams::new(1.0, 0.0), live_condition(name).unwrap(), 1, Reaction::Adapt));
        run.setup(&[("a.py".into(), "x = 1\n".into())], &[], true);
        let policy: Value = serde_json::from_str(&fs::read_to_string(run.state_dir().join("policy.json")).unwrap()).unwrap();
        assert_eq!(policy["warn"]["uncommitted"], json!(name == "warn+uncommitted"), "{name}");
        let _ = fs::remove_dir_all(&run.root);
    }
    let p = WorkloadParams::new(2.0, 0.0);
    let before = generate_long(&p, &LongParams { features: 3, feature_modules: 5, disruptors: 2, revise: None }).unwrap();
    let zero = generate_long(&p, &LongParams { features: 3, feature_modules: 5, disruptors: 2, revise: Some(0.0) }).unwrap();
    let prompts = |ts: &[Task]| ts.iter().map(prompt).collect::<Vec<_>>();
    assert_eq!(prompts(&zero.workload.tasks), prompts(&before.workload.tasks), "the same prompts");
    assert_eq!(zero.workload.files, before.workload.files);
    let all = live_workload(true, mascc_bench::workload::Variant::Long, &LongParams { features: 3, feature_modules: 5, disruptors: 2, revise: Some(1.0) }, 2, 0.0, 0, 0.0, 1.0).unwrap();
    assert!(all.workload.tasks.iter().filter(|t| t.kind == TaskKind::Disruptor).all(|t| t.revise && prompt(t).contains("make a second change: ")));
    let feats = |ts: &[Task]| ts.iter().filter(|t| t.kind == TaskKind::Feature).map(prompt).collect::<Vec<_>>();
    assert_eq!(feats(&all.workload.tasks), feats(&before.workload.tasks));
    let goals = &all.workload.harness.iter().find(|(k, _)| k == "goals.py").unwrap().1;
    assert!(Regex::new(r#"\\"revise\\": ?true"#).unwrap().is_match(goals), "the hidden goal check judges the final version");
    let _ = Path::new(".");
}
