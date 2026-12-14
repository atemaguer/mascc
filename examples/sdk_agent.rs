//! A scripted agent that uses mascc only through the SDK: the same program, whatever the coordinator. It opens mascc
//! for its workspace with the default options, so the environment decides where the coordinator is: the store of this
//! machine (no `MASCC_SERVER`), or a coordinator on another machine (`MASCC_SERVER`, `MASCC_TOKEN`, `MASCC_CA`; or a
//! clone joined with `mascc workspace join`, which names them itself).
//!
//! Run it: `sdk_agent <workspace dir> <session> <name> <step>...`, each step one JSON value, run in order:
//! - `{"read": "<path>"}`: read a file and observe the read
//! - `{"edit": ["<path>", "<old>", "<new>"]}`: change a file and observe the write
//! - `{"git": ["<arg>", …]}`: run git in the workspace
//! - `{"warnings": true}`: print the warnings waiting (`invalidations`); `{"warnings": "digest"}`: with the digest
//! - `{"land": true}`: commit (land) the work and print the result
//!
//! It prints one JSON line per step that has an answer (`{"warnings": …}`, `{"land": …}`) and exits 0, or prints the
//! error and exits 1.

use std::path::{Path, PathBuf};
use std::process::Command;

use mascc_stig_sdk::{open, BeginOptions, InvalidationsOptions, LandOptions, OpenOptions, ReadObservation, WriteObservation};
use serde_json::{json, Value};

fn git(cwd: &Path, args: &[String]) -> Result<(), String> {
    let out = Command::new("git").args(args).current_dir(cwd).output().map_err(|e| e.to_string())?;
    if !out.status.success() {
        return Err(format!("git {args:?}: {}", String::from_utf8_lossy(&out.stderr)));
    }
    Ok(())
}

fn run(dir: &Path, session: &str, name: &str, steps: &[Value]) -> Result<(), Box<dyn std::error::Error>> {
    let m = open(dir, OpenOptions::default())?;
    let t = m.begin(BeginOptions::new(dir).agent(name).session(session))?;
    for step in steps {
        if let Some(p) = step.get("read").and_then(Value::as_str) {
            let text = std::fs::read_to_string(dir.join(p))?;
            t.observe(ReadObservation { content: Some(text), ..ReadObservation::new(p) })?;
        } else if let Some(e) = step.get("edit").and_then(Value::as_array) {
            let s = |i: usize| e.get(i).and_then(Value::as_str).unwrap_or_default().to_string();
            let (p, old, new) = (s(0), s(1), s(2));
            let before = std::fs::read_to_string(dir.join(&p))?;
            if !before.contains(&old) {
                return Err(format!("{p} does not contain {old:?}").into());
            }
            let after = before.replacen(&old, &new, 1);
            std::fs::write(dir.join(&p), &after)?;
            t.observe(WriteObservation { before: Some(before), after: Some(after), ..WriteObservation::new(&p) })?;
        } else if let Some(a) = step.get("git").and_then(Value::as_array) {
            let args: Vec<String> = a.iter().filter_map(Value::as_str).map(str::to_string).collect();
            git(dir, &args)?;
        } else if let Some(how) = step.get("warnings") {
            // `"digest"`: a natural break of the agent's (the digest comes too).
            let w = t.invalidations_with(&InvalidationsOptions { digest: how == "digest", ..Default::default() })?;
            println!("{}", json!({ "warnings": serde_json::to_value(&w)? }));
        } else if step.get("land").is_some() {
            let r = t.commit(&LandOptions::default())?;
            println!("{}", json!({ "land": serde_json::to_value(&r)? }));
        } else {
            return Err(format!("unknown step {step}").into());
        }
    }
    m.close()?;
    Ok(())
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.len() < 3 {
        eprintln!("usage: sdk_agent <workspace dir> <session> <name> <step>...");
        std::process::exit(2);
    }
    let steps: Result<Vec<Value>, _> = args[3..].iter().map(|s| serde_json::from_str::<Value>(s)).collect();
    let steps = match steps {
        Ok(s) => s,
        Err(e) => {
            eprintln!("sdk_agent: a step is not JSON: {e}");
            std::process::exit(2);
        }
    };
    if let Err(e) = run(&PathBuf::from(&args[0]), &args[1], &args[2], &steps) {
        println!("{}", json!({ "error": e.to_string() }));
        std::process::exit(1);
    }
}
