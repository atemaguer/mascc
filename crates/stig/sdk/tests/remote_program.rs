//! The same SDK program (examples/sdk_agent.rs) against a coordinator on this machine and against one on another
//! machine (docs/several-machines.md: the same SDK program, unchanged). Two agents: A changes area's signature and its
//! call; B reads area and is warned with A's code; A lands; B's call of the old signature is rejected; B brings the
//! target in, updates its call and lands. Locally the agents work in two git worktrees of one repository, on its
//! store. Remotely one host simulates three machines (separate HOME, state directory and `MASCC_MACHINE`): the
//! coordinator (`mascc serve --listen` on localhost, TLS, tokens) and two machines with clones joined to it; the program
//! gets nothing but `MASCC_SERVER`, `MASCC_TOKEN` and `MASCC_CA`.
//!
//! It runs target/release/mascc (or `MASCC_BIN`) and the example binary cargo builds next to this test: build first.

use std::io::BufRead;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use serde_json::{json, Value};

const GEO: &str = "# geometry\n\n\ndef area(w, h):\n    return w * h\n";
const REPORT: &str = "# report\nfrom pkg import geo\n\n\ndef summary(w, h):\n    return \"area \" + str(geo.area(w, h))\n";

fn mascc_bin() -> PathBuf {
    match std::env::var("MASCC_BIN") {
        Ok(b) if !b.trim().is_empty() => PathBuf::from(b.trim()),
        _ => Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../target/release/mascc"),
    }
}

/// The example binary, next to this test's own (target/<profile>/examples/sdk_agent): `cargo test -p mascc-stig-sdk` builds
/// it (a run filtered to this test file alone does not: build it first, `cargo build --release --examples`).
fn program() -> PathBuf {
    let exe = std::env::current_exe().unwrap();
    let p = exe.parent().unwrap().parent().unwrap().join("examples").join("sdk_agent");
    assert!(p.exists(), "{} is not built: cargo build --release -p mascc-stig-sdk --examples", p.display());
    p
}

/// A machine: its environment (HOME, state directory, machine name), nothing inherited of mascc's.
fn machine_env(base: &Path, name: &str) -> Vec<(String, String)> {
    let home = base.join(name).join("home");
    std::fs::create_dir_all(&home).unwrap();
    vec![
        ("HOME".into(), home.to_string_lossy().into_owned()),
        ("MASCC_HOME".into(), home.join(".mascc").to_string_lossy().into_owned()),
        ("MASCC_MACHINE".into(), name.into()),
        ("MASCC_DAEMON".into(), "off".into()),
        // The agents bring the target in themselves (a clone on another machine is never synced by the coordinator;
        // the local run is made to do the same).
        ("MASCC_SYNC".into(), "advise".into()),
        ("MASCC_FORWARD_LINGER_MS".into(), "3000".into()),
        ("GIT_AUTHOR_NAME".into(), "t".into()),
        ("GIT_AUTHOR_EMAIL".into(), "t@example.com".into()),
        ("GIT_COMMITTER_NAME".into(), "t".into()),
        ("GIT_COMMITTER_EMAIL".into(), "t@example.com".into()),
        ("GIT_CONFIG_NOSYSTEM".into(), "1".into()),
    ]
}

fn command(prog: &Path, args: &[&str], cwd: &Path, env: &[(String, String)]) -> Command {
    let mut c = Command::new(prog);
    c.args(args).current_dir(cwd);
    for (k, _) in std::env::vars() {
        if k.starts_with("MASCC_") {
            c.env_remove(k);
        }
    }
    for (k, v) in env {
        c.env(k, v);
    }
    c
}

fn run(prog: &Path, args: &[&str], cwd: &Path, env: &[(String, String)]) -> (i32, String, String) {
    let o = command(prog, args, cwd, env).output().unwrap();
    (o.status.code().unwrap_or(-1), String::from_utf8_lossy(&o.stdout).into_owned(), String::from_utf8_lossy(&o.stderr).into_owned())
}

fn git(cwd: &Path, args: &[&str], env: &[(String, String)]) {
    let (code, _, err) = run(Path::new("git"), args, cwd, env);
    assert_eq!(code, 0, "git {args:?}: {err}");
}

/// Run the agent program: its JSON lines.
fn agent(dir: &Path, session: &str, name: &str, env: &[(String, String)], steps: &[Value]) -> Vec<Value> {
    let steps: Vec<String> = steps.iter().map(Value::to_string).collect();
    let mut args = vec![dir.to_str().unwrap(), session, name];
    args.extend(steps.iter().map(String::as_str));
    let (code, out, err) = run(&program(), &args, dir, env);
    assert_eq!(code, 0, "sdk_agent {name}: {out}{err}");
    out.lines().map(|l| serde_json::from_str(l).unwrap()).collect()
}

fn edit(p: &str, old: &str, new: &str) -> Value {
    json!({ "edit": [p, old, new] })
}

/// What the scenario saw: B's warnings, and the results of the landings (A's, B's rejected, B's after the update).
fn scenario(a: (&Path, &[(String, String)]), b: (&Path, &[(String, String)]), main_is_origin: bool) -> (Value, Vec<Value>) {
    let (a_dir, a_env) = a;
    let (b_dir, b_env) = b;
    agent(a_dir, "sess-a", "alice", a_env, &[
        json!({ "read": "pkg/geo.py" }),
        edit("pkg/geo.py", "def area(w, h):\n    return w * h", "def area(w, h, unit):\n    return w * h * unit"),
        edit("pkg/report.py", "str(geo.area(w, h))", "str(geo.area(w, h, 1))"),
    ]);
    let warned = agent(b_dir, "sess-b", "bob", b_env, &[json!({ "read": "pkg/geo.py" }), json!({ "warnings": "digest" })]);
    let mut lands = Vec::new();
    let a_land = agent(a_dir, "sess-a", "alice", a_env, &[json!({ "git": ["add", "-A"] }), json!({ "git": ["commit", "-qm", "alice: unit"] }), json!({ "land": true })]);
    lands.push(a_land[0]["land"].clone());
    let b_land = agent(b_dir, "sess-b", "bob", b_env, &[
        edit("pkg/report.py", "def summary(w, h):", "def double(w, h):\n    return geo.area(w, h) * 2\n\n\ndef summary(w, h):"),
        json!({ "git": ["add", "-A"] }),
        json!({ "git": ["commit", "-qm", "bob: double"] }),
        json!({ "land": true }),
    ]);
    lands.push(b_land[0]["land"].clone());
    let target = if main_is_origin { vec!["fetch", "-q", "origin", "main"] } else { vec![] };
    let merge_from = if main_is_origin { "origin/main" } else { "main" };
    let mut steps = vec![];
    if !target.is_empty() {
        steps.push(json!({ "git": target }));
    }
    steps.extend([
        json!({ "git": ["merge", "-q", "--no-edit", merge_from] }),
        json!({ "read": "pkg/geo.py" }),
        edit("pkg/report.py", "return geo.area(w, h) * 2", "return geo.area(w, h, 1) * 2"),
        json!({ "git": ["add", "-A"] }),
        json!({ "git": ["commit", "-qm", "bob: unit"] }),
        json!({ "land": true }),
    ]);
    let again = agent(b_dir, "sess-b", "bob", b_env, &steps);
    lands.push(again[0]["land"].clone());
    (warned[0]["warnings"].clone(), lands)
}

fn check(warnings: &Value, lands: &[Value]) {
    let text = warnings.to_string();
    assert!(text.contains("changed the signature of area") && text.contains("def area(w, h, unit)"), "B is warned with A's code: {warnings:#}");
    let outcomes: Vec<&str> = lands.iter().map(|l| l["result"].as_str().unwrap_or("?")).collect();
    assert_eq!(outcomes, ["landed", "rejected", "landed"], "{lands:#?}");
    assert!(lands[1]["blocking"].to_string().contains("area"), "rejected for the stale call of area: {:#}", lands[1]);
}

fn repo(dir: &Path, env: &[(String, String)]) {
    std::fs::create_dir_all(dir.join("pkg")).unwrap();
    std::fs::write(dir.join("pkg/__init__.py"), "").unwrap();
    std::fs::write(dir.join("pkg/geo.py"), GEO).unwrap();
    std::fs::write(dir.join("pkg/report.py"), REPORT).unwrap();
    git(dir, &["init", "-q", "-b", "main"], env);
    git(dir, &["add", "-A"], env);
    git(dir, &["commit", "-qm", "init"], env);
}

#[test]
fn the_same_sdk_program_against_a_local_coordinator() {
    let tmp = tempfile::Builder::new().prefix("mascc-sdk-local-").tempdir().unwrap();
    let base = std::fs::canonicalize(tmp.path()).unwrap();
    let env = machine_env(&base, "here");
    let main = base.join("main");
    repo(&main, &env);
    for n in ["a", "b"] {
        git(&main, &["worktree", "add", "-q", "-b", n, &format!("../wt-{n}")], &env);
    }
    let (code, _, err) = run(&mascc_bin(), &["setup", "--no-hooks"], &main, &env);
    assert_eq!(code, 0, "{err}");
    let (a, b) = (base.join("wt-a"), base.join("wt-b"));
    let (warnings, lands) = scenario((&a, &env), (&b, &env), false);
    check(&warnings, &lands);
}

#[test]
fn the_same_sdk_program_against_a_coordinator_on_another_machine() {
    let tmp = tempfile::Builder::new().prefix("mascc-sdk-remote-").tempdir().unwrap();
    let base = std::fs::canonicalize(tmp.path()).unwrap();
    let cenv = machine_env(&base, "coord");
    let main = base.join("coord").join("main");
    repo(&main, &cenv);
    let m = mascc_bin();
    let ok = |args: &[&str]| {
        let (code, out, err) = run(&m, args, &main, &cenv);
        assert_eq!(code, 0, "mascc {args:?}: {err}");
        out.trim().to_string()
    };
    ok(&["setup", "--no-hooks"]);
    let ca = ok(&["serve", "--tls-init"]);
    let (ta, tb) = (ok(&["serve", "--token-add", "alice"]), ok(&["serve", "--token-add", "bob"]));
    let remote = ok(&["workspace", "remote"]);
    let mut server = command(&m, &["serve", "--tick", "20", "--listen", "127.0.0.1:0"], &main, &cenv).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped()).spawn().unwrap();
    let mut line = String::new();
    let mut r = std::io::BufReader::new(server.stderr.take().unwrap());
    let port = loop {
        line.clear();
        assert!(r.read_line(&mut line).unwrap() > 0, "mascc serve ended");
        if let Some(at) = line.find("https://127.0.0.1:") {
            break line[at + 18..].chars().take_while(char::is_ascii_digit).collect::<String>();
        }
    };
    struct Kill(std::process::Child);
    impl Drop for Kill {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let _server = Kill(server);
    let server_at = format!("127.0.0.1:{port}");
    // Each machine: a clone of the shared remote joined to the coordinator (no hooks: the program is the harness).
    let mut clones = Vec::new();
    for (name, token, branch) in [("m1", &ta, "a"), ("m2", &tb, "b")] {
        let mut env = machine_env(&base, name);
        let dir = base.join(name).join(branch);
        let (code, out, err) = run(&m, &["workspace", "join", dir.to_str().unwrap(), "--server", &server_at, "--remote", &remote, "--ca", &ca, "--token", token, "--branch", branch, "--agent", "none"], &base, &env);
        assert_eq!(code, 0, "join: {out}{err}");
        env.extend([("MASCC_SERVER".to_string(), server_at.clone()), ("MASCC_TOKEN".to_string(), token.clone()), ("MASCC_CA".to_string(), ca.clone())]);
        clones.push((std::fs::canonicalize(dir).unwrap(), env));
    }
    let (warnings, lands) = scenario((&clones[0].0, &clones[0].1), (&clones[1].0, &clones[1].1), true);
    check(&warnings, &lands);
    // What landed is on the shared remote.
    let (_, log, _) = run(Path::new("git"), &["log", "--format=%s", "main"], Path::new(&remote), &cenv);
    assert!(log.contains("bob: unit") && log.contains("alice: unit"), "{log}");
    std::thread::sleep(Duration::from_millis(10));
}
