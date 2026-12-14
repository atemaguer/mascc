//! mascc daemon: the background runner the hook starts at a boundary (mascc-stig-hooks's
//! automation: the runner lock; mascc-stig-check's autoland: one run).

use super::land::big_stack;
use super::out;
use crate::args::{flag, parse_cli, string, Cli};
use crate::context::{log_error, require_enabled};
use mascc_stig_check::autoland::{run_auto, AutoOutcome};
use mascc_stig_hooks::automation::{acquire_runner, ask_again, release_runner, runner_pid, take_again};
use serde_json::{json, Value};

const USAGE: &str = include_str!("../../help/daemon.txt");

pub fn run(args: &[String]) -> crate::Result<i32> {
    let opts = [string("txn"), flag("done"), flag("json"), flag("branches")];
    let p = match parse_cli("daemon", args, &opts, USAGE, false) {
        // The contract: 2 for wrong usage (spec/gaps.md "CLI exit codes").
        Cli::Exit(c) => return Ok(if c == 0 { 0 } else { 2 }),
        Cli::Run(p) => p,
    };
    // The outer level's background fetch (spec/daemon.md): fetch the other branches' summaries, tell the agents here.
    if p.flag("branches") {
        let ctx = crate::context::resolve_context(&crate::context::cwd()).filter(|c| c.is_enabled());
        let _life = ctx.as_ref().map(|c| mascc_stig_hooks::detached::Detached::start(Some(&c.data_dir), "branches", &[&c.repo.common_dir, &c.db_path]));
        return Ok(super::branch::background());
    }
    let id = p.str("txn").and_then(crate::format::js_to_number).filter(|n| n.fract() == 0.0 && *n > 0.0 && n.is_finite()).map(|n| n as i64);
    let Some(id) = id else {
        eprint!("mascc daemon: --txn <id> is required\n\n{USAGE}");
        return Ok(2);
    };
    let Some((ctx, db)) = require_enabled()? else { return Ok(1) };
    let data_dir = ctx.data_dir.clone();
    if !acquire_runner(&data_dir, id)? {
        // The running one goes again. start_runner left the flag when it saw that one; not when two hooks both found
        // none running and each started a runner, and the other took the lock first: this request is folded into it.
        ask_again(&data_dir, id, p.flag("done"));
        if p.flag("json") {
            let pid = runner_pid(&data_dir, id);
            out(&format!("{}\n", mascc_stig_core::json::pretty(&json!([{ "action": "busy", "pid": pid }]))));
        }
        return Ok(0);
    }
    // Registered for `mascc status`, and watching what it works for: the repository, the store, the work's workspace.
    let locator = mascc_stig_store::Store::get_txn(&db, id).ok().flatten().map(|t| std::path::PathBuf::from(t.workspace.locator.clone()));
    let mut watch: Vec<&std::path::Path> = vec![&ctx.repo.common_dir, &ctx.db_path];
    if let Some(l) = locator.as_deref() {
        watch.push(l);
    }
    let life = std::sync::Mutex::new(mascc_stig_hooks::detached::Detached::start(Some(&data_dir), "runner", &watch));
    drop(db);
    // Its waits look at the lifeline: what it works for gone, it ends there (the lock it leaves names a dead pid).
    let sleep = |ms: u64| {
        if !life.lock().unwrap_or_else(|p| p.into_inner()).sleep(std::time::Duration::from_millis(ms)) {
            release_runner(&data_dir, id);
            life.lock().unwrap_or_else(|p| p.into_inner()).end();
            std::process::exit(0);
        }
    };
    let done_flag = p.flag("done");
    let result = big_stack(|| -> Result<Vec<AutoOutcome>, String> {
        let db = crate::context::open_store(&ctx.db_path).map_err(|e| e.to_string())?;
        let mut outcomes: Vec<AutoOutcome> = vec![];
        let mut held = true;
        let r = (|| -> Result<(), String> {
            let mut done = done_flag;
            if take_again(&data_dir, id) == Some(true) {
                done = true;
            }
            loop {
                outcomes.push(run_auto(&db, &ctx, id, done, 2000, &sleep).map_err(|e| e.to_string())?);
                let mut again = take_again(&data_dir, id);
                if again.is_none() {
                    release_runner(&data_dir, id);
                    held = false;
                    // A signal that arrived between the last check and the release: take the lock back and go again.
                    again = take_again(&data_dir, id);
                    let Some(a) = again else { break };
                    if !acquire_runner(&data_dir, id).map_err(|e| e.to_string())? {
                        ask_again(&data_dir, id, a); // another runner took over: it goes again
                        break;
                    }
                    held = true;
                }
                done = again == Some(true);
            }
            Ok(())
        })();
        if held {
            release_runner(&data_dir, id);
        }
        r.map(|_| outcomes)
    });
    match result {
        Ok(outcomes) => {
            if p.flag("json") {
                out(&format!("{}\n", mascc_stig_core::json::pretty(&Value::Array(outcomes.iter().map(AutoOutcome::to_json).collect()))));
            }
            Ok(0)
        }
        Err(e) => {
            log_error(Some(&data_dir), &e);
            eprintln!("mascc daemon: {e}");
            Ok(1)
        }
    }
}
