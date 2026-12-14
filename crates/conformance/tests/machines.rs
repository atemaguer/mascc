//! The coordinator across machines (spec/grpc.md "Transport", "Identity", "The forwarding
//! process", "Landing from another machine"). One host simulates three machines: the coordinator (the sandbox's main
//! checkout, its store and `mascc serve --listen` on localhost with TLS and tokens), and machines `m1` and `m2`, each
//! with its own HOME and state directory, its own `MASCC_MACHINE`, and a clone of the shared remote joined to the
//! coordinator (`mascc workspace join`). Agents work through hooks in their clones; nothing on m1 or m2 reaches the
//! coordinator but over TCP and through the shared remote.

use mascc_conformance::scenario::{AREA_SIG, FILES};
use mascc_conformance::*;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// The coordinator's server, on TCP (and its Unix socket), stopped when dropped.
struct Coordinator {
    child: Child,
    port: u16,
}

impl Drop for Coordinator {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// `mascc serve --listen 127.0.0.1:<port>` (0: any) in the sandbox's main checkout; waits for its "listening" line.
fn serve(sb: &Sandbox, port: u16) -> Coordinator {
    serve_with(sb, port, &[])
}

/// [`serve`] with more environment for the coordinator.
fn serve_with(sb: &Sandbox, port: u16, extra: &[(&str, &str)]) -> Coordinator {
    let mut env = vec![(env::MACHINE, "coord")];
    env.extend_from_slice(extra);
    let (cmd, pre) = sb.bin.split_first().expect("a mascc command line");
    let mut child = Command::new(cmd)
        .args(pre)
        .args(["serve", "--tick", "20", "--listen", &format!("127.0.0.1:{port}")])
        .current_dir(&sb.main)
        .env_clear()
        .envs(sb.process_env(&env))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start mascc serve");
    let err = child.stderr.take().expect("stderr");
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut r = BufReader::new(err);
        let mut line = String::new();
        while r.read_line(&mut line).unwrap_or(0) > 0 {
            if let Some(at) = line.find("https://127.0.0.1:") {
                let port: String = line[at + 18..].chars().take_while(char::is_ascii_digit).collect();
                let _ = tx.send(port.parse::<u16>().ok());
            }
            line.clear();
        }
        let _ = tx.send(None);
    });
    let port = rx.recv_timeout(Duration::from_secs(30)).ok().flatten().expect("mascc serve said where it listens");
    Coordinator { child, port }
}

/// The three machines of a test.
struct Net {
    sb: Sandbox,
    remote: String,
    ca: String,
    tokens: Vec<(String, String)>,
}

/// One machine without the coordinator: its environment.
struct Machine {
    name: String,
    home: PathBuf,
}

impl Machine {
    fn env(&self) -> Vec<(String, String)> {
        vec![
            ("HOME".into(), self.home.s().into()),
            (env::HOME.into(), self.home.join(".mascc").s().into()),
            (env::MACHINE.into(), self.name.clone()),
            ("MASCC_FORWARD_LINGER_MS".into(), "5000".into()),
        ]
    }
}

fn pairs(v: &[(String, String)]) -> Vec<(&str, &str)> {
    v.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect()
}

impl Net {
    /// The coordinator's repository (FILES), mascc set up, a self-signed certificate, a token per user, and the
    /// shared remote.
    fn new(users: &[&str]) -> Net {
        let sb = Sandbox::with(RepoOptions::new().files(FILES).workspaces(&[]));
        sb.set_env(env::MACHINE, "coord");
        let r = sb.mascc(&["serve", "--tls-init"], &sb.main);
        assert_eq!(r.code, 0, "{}", r.stderr);
        let ca = r.stdout.trim().to_string();
        let tokens = users
            .iter()
            .map(|u| {
                let t = sb.mascc(&["serve", "--token-add", u], &sb.main);
                assert_eq!(t.code, 0, "{}", t.stderr);
                (u.to_string(), t.stdout.trim().to_string())
            })
            .collect();
        let remote = sb.mascc(&["workspace", "remote"], &sb.main);
        assert_eq!(remote.code, 0, "{}", remote.stderr);
        Net { remote: remote.stdout.trim().to_string(), ca, tokens, sb }
    }

    fn token(&self, user: &str) -> String {
        self.tokens.iter().find(|(u, _)| u == user).map(|(_, t)| t.clone()).expect("a token")
    }

    fn machine(&self, name: &str) -> Machine {
        let home = self.sb.base.join(name).join("home");
        std::fs::create_dir_all(&home).unwrap();
        Machine { name: name.into(), home }
    }

    /// mascc on a machine.
    fn on(&self, m: &Machine, args: &[&str], cwd: &Path) -> Run {
        self.sb.mascc_with(args, cwd, None, &pairs(&m.env()))
    }

    /// Join a new clone on `m` (its directory `<m>/<name>`, on branch `<name>`) as `user`.
    fn join(&self, m: &Machine, name: &str, user: &str, port: u16) -> PathBuf {
        let dir = self.sb.base.join(&m.name).join(name);
        let server = format!("127.0.0.1:{port}");
        let token = self.token(user);
        let r = self.on(m, &["workspace", "join", dir.s(), "--server", &server, "--remote", &self.remote, "--token", &token, "--ca", &self.ca, "--branch", name, "--json"], &self.sb.base);
        assert_eq!(r.code, 0, "join: {}{}", r.stdout, r.stderr);
        let v: Value = serde_json::from_str(&r.stdout).expect("join --json");
        assert_eq!(v["user"], json!(user));
        assert_eq!(v["machine"], json!(m.name));
        std::fs::canonicalize(dir).unwrap()
    }

    /// An agent on `m`, working in `clone`.
    fn agent<'a>(&'a self, m: &Machine, session: &str, clone: &Path) -> ClaudeAgent<'a> {
        let mut a = ClaudeAgent::new(&self.sb, session, clone);
        for (k, v) in m.env() {
            a = a.env(&k, &v);
        }
        a
    }

    /// The clone publishes and sends what its hooks queued, and takes the news (what the forwarding process does in
    /// the background, now).
    fn settle(&self, m: &Machine, clone: &Path) {
        let r = self.on(m, &["workspace", "publish"], clone);
        assert_eq!(r.code, 0, "publish: {}{}", r.stdout, r.stderr);
    }

    fn land(&self, m: &Machine, clone: &Path) -> (i32, Value) {
        let r = self.on(m, &["land", "--json"], clone);
        let v: Value = serde_json::from_str(&r.stdout).unwrap_or_else(|_| panic!("land --json printed no JSON (exit {}): {}{}", r.code, r.stdout, r.stderr));
        (r.code, v["results"][0].clone())
    }
}

fn commit_all(clone: &Path, msg: &str) {
    git(clone, &["add", "-A"]);
    git(clone, &["commit", "-q", "-m", msg]);
}

/// The warnings an agent was told, with their code lines.
fn told(r: &CallResult) -> String {
    r.context.clone()
}

/// The scenario through hooks: A on m1 changes area's signature and its call; B on m2 uses area and is warned with
/// A's code; A lands; B's landing is rejected for its stale call; B merges the target, updates the call, and lands.
#[test]
fn two_machines_one_coordinator_over_tls_through_hooks() {
    let net = Net::new(&["alice", "bob"]);
    let c = serve(&net.sb, 0);
    let (m1, m2) = (net.machine("m1"), net.machine("m2"));
    let a_dir = net.join(&m1, "a", "alice", c.port);
    let b_dir = net.join(&m2, "b", "bob", c.port);
    let a = net.agent(&m1, "sess-alice", &a_dir).env(env::AGENT, "alice");
    let b = net.agent(&m2, "sess-bob", &b_dir).env(env::AGENT, "bob");

    a.read("pkg/geo.py");
    a.edit("pkg/geo.py", AREA_SIG.0, AREA_SIG.1);
    a.edit("pkg/report.py", "str(geo.area(w, h))", "str(geo.area(w, h, 1))");
    net.settle(&m1, &a_dir);
    b.read("pkg/geo.py");
    net.settle(&m2, &b_dir);
    // B's next step shows the warning from its cache: A's change of area, with A's code.
    let next = b.read("pkg/report.py");
    let text = told(&next);
    assert!(text.contains("changed the signature of area"), "B is warned about area: {text}");
    assert!(text.contains("def area(w, h, unit)"), "with A's code: {text}");
    assert!(text.contains("[stale_read]"), "and the finding's code: {text}");
    assert!(text.contains("alice"), "naming who: {text}");
    // The coordinator records what B's hook printed for its warnings (capture.shownSizes), as on its own machine.
    net.settle(&m2, &b_dir);
    let block = &text[text.find("[mascc] 1 warning about parallel work").expect("the warnings, counted")..];
    let block = block.split("\n\n").next().unwrap_or(block);
    let sizes: Vec<Value> = net
        .sb
        .sql("SELECT json_extract(detail_json, '$.delivered') AS d FROM notification WHERE recipient_session = 'sess-bob' AND delivered_at IS NOT NULL ORDER BY id", &[])
        .iter()
        .filter_map(|r| r["d"].as_str().and_then(|d| serde_json::from_str(d).ok()))
        .collect();
    let whole: Vec<i64> = sizes.iter().filter_map(|d| d["deliveryChars"].as_i64()).collect();
    assert_eq!(whole, vec![block.chars().count() as i64], "the whole text, once: {sizes:?}\n{block}");
    assert!(sizes.iter().all(|d| d["chars"].as_i64().is_some_and(|c| c > 0)), "{sizes:?}");

    // A lands from m1: the landing check runs on the coordinator, which pushes to the shared remote.
    commit_all(&a_dir, "alice: unit");
    let (code, r) = net.land(&m1, &a_dir);
    assert_eq!((code, r["result"].as_str()), (land::exit::LANDED, Some(land::LANDED)), "{r:#}");
    let landed = git(&a_dir, &["ls-remote", &net.remote, "refs/heads/main"]);
    assert!(!landed.is_empty());

    // B writes a call against the signature it read, and is rejected.
    b.edit("pkg/report.py", "def summary(w, h):", "def double(w, h):\n    return geo.area(w, h) * 2\n\n\ndef summary(w, h):");
    commit_all(&b_dir, "bob: double");
    let (code, r) = net.land(&m2, &b_dir);
    assert_eq!((code, r["result"].as_str()), (land::exit::REJECTED, Some(land::REJECTED)), "{r:#}");
    let blocking = r["blocking"].as_array().cloned().unwrap_or_default();
    assert!(
        blocking.iter().any(|f| f["message"].as_str().is_some_and(|m| m.contains("area")) && f["path"].as_str().is_some_and(|p| p.contains("report.py") || p.contains("geo.py"))),
        "rejected for the stale call of area: {r:#}"
    );

    // B brings the target in, updates its call, and lands.
    git(&b_dir, &["fetch", "-q", "origin", "main"]);
    git(&b_dir, &["merge", "-q", "--no-edit", "origin/main"]);
    b.read("pkg/geo.py");
    b.edit("pkg/report.py", "return geo.area(w, h) * 2", "return geo.area(w, h, 1) * 2");
    commit_all(&b_dir, "bob: double, with unit");
    let (code, r) = net.land(&m2, &b_dir);
    assert_eq!((code, r["result"].as_str()), (land::exit::LANDED, Some(land::LANDED)), "{r:#}");
    let main = git(&net.sb.main, &["ls-remote", &net.remote, "refs/heads/main"]);
    let tip = main.split_whitespace().next().unwrap().to_string();
    git(&net.sb.main, &["fetch", "-q", &net.remote, "main"]);
    let report = git(&net.sb.main, &["show", &format!("{tip}:pkg/report.py")]);
    assert!(report.contains("geo.area(w, h, 1) * 2") && report.contains("str(geo.area(w, h, 1))"), "{report}");

    // The coordinator recorded both machines' work under their users, by their machines.
    let rows = net.sb.sql("SELECT machine, user FROM workspace WHERE kind = 'clone' ORDER BY machine", &[]);
    assert_eq!(rows, vec![json!({"machine": "m1", "user": "alice"}), json!({"machine": "m2", "user": "bob"})]);
}

/// The coordinator reads a clone of another machine only from its work-in-progress ref: every content path works with
/// the clone's directory absent from the coordinator's machine (here: moved away while the coordinator works).
#[test]
fn the_coordinator_reads_another_machines_clone_without_its_directory() {
    let net = Net::new(&["alice", "bob"]);
    let c = serve(&net.sb, 0);
    let (m1, m2) = (net.machine("m1"), net.machine("m2"));
    let a_dir = net.join(&m1, "a", "alice", c.port);
    let b_dir = net.join(&m2, "b", "bob", c.port);
    let a = net.agent(&m1, "sess-alice", &a_dir);
    let b = net.agent(&m2, "sess-bob", &b_dir);
    a.read("pkg/geo.py");
    a.edit("pkg/geo.py", AREA_SIG.0, AREA_SIG.1);
    b.read("pkg/geo.py");
    b.edit("pkg/report.py", "def summary(w, h):", "def double(w, h):\n    return geo.area(w, h) * 2\n\n\ndef summary(w, h):");
    commit_all(&b_dir, "bob: double");
    net.settle(&m1, &a_dir);
    net.settle(&m2, &b_dir);
    let b_txn = net.sb.sql("SELECT t.id FROM txn t JOIN workspace w ON w.id = t.workspace_id WHERE w.machine = 'm2' AND t.status = 'open'", &[])[0]["id"].as_i64().expect("B's work");

    // Away: the coordinator's machine has no such directories.
    let (a_away, b_away) = (a_dir.with_extension("away"), b_dir.with_extension("away"));
    std::fs::rename(&a_dir, &a_away).unwrap();
    std::fs::rename(&b_dir, &b_away).unwrap();
    let main = net.sb.main.clone();
    let status = net.sb.json(&["status", "--json"], &main);
    assert!(status.to_string().contains("m2"), "status names the other machine's work: {status}");
    let check = net.sb.json_codes(&["check", "--live", "--all", "--json"], &main, &[0, 1]);
    assert!(check.to_string().contains("area"), "check --live judges the clones' published writes: {check}");
    let diff = net.sb.mascc(&["diff", "--uncommitted", "area"], &main);
    assert_eq!(diff.code, 0, "{}", diff.stderr);
    assert!(diff.stdout.contains("unit"), "diff --uncommitted shows A's published change: {}", diff.stdout);
    let list = net.sb.mascc(&["workspace", "list", "--json"], &main);
    assert_eq!(list.code, 0, "{}", list.stderr);
    let dry = net.sb.mascc(&["land", "--json", "--dry-run", "--txn", &b_txn.to_string()], &main);
    assert!(land::exit::ALL.contains(&dry.code), "{}{}", dry.stdout, dry.stderr);
    let v: Value = serde_json::from_str(&dry.stdout).expect("land --json");
    assert_eq!(v["results"][0]["result"], json!("would-land"), "B's committed work, from the shared remote: {v:#}");
    std::fs::rename(&a_away, &a_dir).unwrap();
    std::fs::rename(&b_away, &b_dir).unwrap();
}

/// The coordinator goes down: the hook still answers at once, its events queue on the machine, and the agent is told
/// once; when the coordinator is back, the forwarding process delivers them, each once.
#[test]
fn coordinator_down_then_up_events_queue_and_are_delivered_once() {
    let net = Net::new(&["bob"]);
    let c = serve(&net.sb, 0);
    let port = c.port;
    let m2 = net.machine("m2");
    let b_dir = net.join(&m2, "b", "bob", port);
    let b = net.agent(&m2, "sess-bob", &b_dir);
    b.read("pkg/geo.py");
    net.settle(&m2, &b_dir);
    let calls = |sb: &Sandbox| sb.sql("SELECT COUNT(*) AS n FROM call WHERE session_id = 'sess-bob'", &[])[0]["n"].as_i64().unwrap();
    assert_eq!(calls(&net.sb), 1);
    drop(c);

    let t0 = Instant::now();
    b.read("pkg/report.py");
    b.edit("pkg/report.py", "def summary(w, h):", "def double(w, h):\n    return 2\n\n\ndef summary(w, h):");
    assert!(t0.elapsed() < Duration::from_secs(20), "the hook never waits for the coordinator");
    // The agent is told once the coordinator has not answered for a while (the forwarding process keeps trying).
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut note = String::new();
    while Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(500));
        let r = b.read("README.md");
        if r.context.contains("has not answered") {
            note = r.context.clone();
            break;
        }
    }
    assert!(note.contains("is sent when it answers again"), "the agent is told that news may be missing: {note}");
    let again = b.read("README.md");
    assert!(!again.context.contains("has not answered"), "once per outage: {}", again.context);
    let queued = std::fs::read_dir(b_dir.join(".git/mascc-remote/queue")).unwrap().count();
    assert!(queued >= 8, "the events wait on the machine ({queued})");

    let _back = serve(&net.sb, port);
    // The clone's forwarding process (in the background) sends them: 1 + 2 reads + 1 edit + the README reads.
    let deadline = Instant::now() + Duration::from_secs(60);
    let want = 1 + 3 + ((queued as i64 - 6) / 2);
    while calls(&net.sb) < want && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(200));
    }
    let n = calls(&net.sb);
    assert!(n >= want, "the queued events were delivered ({n} calls, {want} expected)");
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(calls(&net.sb), n, "each once");
    let dup = net.sb.sql("SELECT tool_use_id, COUNT(*) AS n FROM call WHERE session_id = 'sess-bob' GROUP BY tool_use_id HAVING n > 1", &[]);
    assert!(dup.is_empty(), "no call recorded twice: {dup:?}");
    let writes = net.sb.sql("SELECT COUNT(*) AS n FROM access a JOIN call c ON c.id = a.call_id WHERE c.session_id = 'sess-bob' AND a.mode = 'write'", &[]);
    assert!(writes[0]["n"].as_i64().unwrap() >= 1, "the edit made while the coordinator was down is recorded: {writes:?}");
}

/// Delivery is at least once: events sent again (their acknowledgement lost) are ignored by the coordinator.
#[test]
fn a_duplicate_delivery_is_ignored() {
    let net = Net::new(&["bob"]);
    let c = serve(&net.sb, 0);
    let m2 = net.machine("m2");
    let b_dir = net.join(&m2, "b", "bob", c.port);
    let b = net.agent(&m2, "sess-bob", &b_dir);
    // Keep a copy of the queue before it is sent.
    b.read("pkg/geo.py");
    b.edit("pkg/geo.py", AREA_SIG.0, AREA_SIG.1);
    let queue = b_dir.join(".git/mascc-remote/queue");
    let saved: Vec<(PathBuf, Vec<u8>)> = std::fs::read_dir(&queue).unwrap().flatten().map(|e| (e.path(), std::fs::read(e.path()).unwrap())).collect();
    assert_eq!(saved.len(), 4, "Pre and Post of two calls");
    net.settle(&m2, &b_dir);
    let count = |q: &str| net.sb.sql(q, &[])[0]["n"].as_i64().unwrap();
    let (calls, accesses) = (count("SELECT COUNT(*) AS n FROM call"), count("SELECT COUNT(*) AS n FROM access"));
    assert_eq!(calls, 2);
    // The acknowledgement was "lost": the clone sends the same events again.
    for (p, b) in &saved {
        std::fs::write(p, b).unwrap();
    }
    std::fs::write(b_dir.join(".git/mascc-remote/acked"), "0\n").unwrap();
    net.settle(&m2, &b_dir);
    assert_eq!((count("SELECT COUNT(*) AS n FROM call"), count("SELECT COUNT(*) AS n FROM access")), (calls, accesses), "applied once");
    assert_eq!(net.sb.sql("SELECT forward_seq FROM workspace WHERE machine = 'm2'", &[])[0]["forward_seq"], json!(4));
    assert_eq!(std::fs::read_to_string(b_dir.join(".git/mascc-remote/acked")).unwrap().trim(), "4");
}

/// A raw call over TCP: connect, TLS or not, and see whether the server answers. With TLS, through `mascc workspace
/// join` and `publish` (the client's own errors), see the tests below.
fn plain_http2_is_refused(port: u16) {
    let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).expect("connect");
    s.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
    // The HTTP/2 preface and an empty SETTINGS frame, in the clear.
    let _ = s.write_all(b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n\x00\x00\x00\x04\x00\x00\x00\x00\x00");
    let mut buf = [0u8; 64];
    let n = s.read(&mut buf).unwrap_or(0);
    // A TLS server answers garbage with a TLS alert (0x15) or closes; never an HTTP/2 SETTINGS frame (type 0x04).
    assert!(n == 0 || buf[0] == 0x15, "a plain-text HTTP/2 client got {:?}", &buf[..n]);
}

/// The TCP listener refuses a client with no token, a wrong token, or a certificate it does not trust (and one that
/// does not speak TLS); a user may not work in another user's workspace.
#[test]
fn tcp_refuses_no_token_a_wrong_token_a_wrong_certificate_and_anothers_workspace() {
    let net = Net::new(&["alice", "bob"]);
    let c = serve(&net.sb, 0);
    let m1 = net.machine("m1");
    let server = format!("127.0.0.1:{}", c.port);
    let dir = |n: &str| net.sb.base.join("m1").join(n);
    let join = |name: &str, extra: &[&str]| {
        let d = dir(name);
        let mut args = vec!["workspace", "join", d.s(), "--server", &server, "--remote", &net.remote];
        args.extend_from_slice(extra);
        net.on(&m1, &args, &net.sb.base)
    };
    let joined = |n: &str| net.sb.sql("SELECT COUNT(*) AS n FROM workspace WHERE kind = 'clone' AND locator LIKE ?", &[json!(format!("%/{n}"))])[0]["n"].as_i64().unwrap();
    // No token.
    let r = join("x1", &["--ca", &net.ca]);
    assert_eq!(r.code, 1, "{}", r.stderr);
    assert!(r.stderr.contains("unauthenticated") && r.stderr.contains("token"), "{}", r.stderr);
    // A token the server doesn't know.
    let r = join("x2", &["--ca", &net.ca, "--token", "0123456789abcdef0123456789abcdef"]);
    assert_eq!(r.code, 1, "{}", r.stderr);
    assert!(r.stderr.contains("unauthenticated") && r.stderr.contains("not one this server accepts"), "{}", r.stderr);
    // A certificate signed by no one the client trusts (another self-signed one).
    let other = Sandbox::with(RepoOptions::new().workspaces(&[]));
    let other_ca = other.mascc(&["serve", "--tls-init"], &other.main).stdout.trim().to_string();
    let token = net.token("alice");
    let r = join("x3", &["--ca", &other_ca, "--token", &token]);
    assert_eq!(r.code, 1, "{}", r.stderr);
    assert!(r.stderr.to_lowercase().contains("certificate"), "the client refuses the server's certificate: {}", r.stderr);
    assert_eq!(joined("x1") + joined("x2") + joined("x3"), 0, "nothing registered");
    // Not TLS at all.
    plain_http2_is_refused(c.port);

    // Alice's clone, then bob's token in it: bob may not work there.
    let a_dir = net.join(&m1, "a", "alice", c.port);
    let a = net.agent(&m1, "sess-alice", &a_dir);
    std::fs::write(a_dir.join(".git/mascc-token"), net.token("bob")).unwrap();
    a.read("pkg/geo.py");
    let r = net.on(&m1, &["workspace", "publish"], &a_dir);
    assert_eq!(r.code, 1, "{}{}", r.stdout, r.stderr);
    assert!(r.stderr.contains("forbidden") && r.stderr.contains("alice"), "{}", r.stderr);
    let r = net.on(&m1, &["land"], &a_dir);
    assert_eq!(r.code, 1, "{}{}", r.stdout, r.stderr);
    assert_eq!(net.sb.sql("SELECT COUNT(*) AS n FROM call", &[])[0]["n"], json!(0), "nothing of bob's recorded in alice's workspace");
    // With her own token again, her events go through.
    std::fs::write(a_dir.join(".git/mascc-token"), net.token("alice")).unwrap();
    net.settle(&m1, &a_dir);
    assert_eq!(net.sb.sql("SELECT COUNT(*) AS n FROM call", &[])[0]["n"], json!(1));
}

/// Wait until the clone's hook tells its agent that the coordinator has not answered (the forwarding process keeps
/// trying in the background): from then on the clone's hook can't check write locks.
fn wait_for_outage(agent: &ClaudeAgent) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(500));
        if agent.read("README.md").context.contains("has not answered") {
            return;
        }
    }
    panic!("the agent was never told that the coordinator does not answer");
}

/// Write locks (`deny` and `ask` path rules) hold for a clone of another machine: its hook denies or asks from the
/// locks its forwarding process keeps from the coordinator, never waiting for the network. When the coordinator does
/// not answer, the lock can't be checked: `lease.unreachable` decides (allow by default, with a note; or deny).
#[test]
fn write_locks_hold_for_a_clone_of_another_machine() {
    use mascc_conformance::anomaly_kit::local_policy;
    let net = Net::new(&["alice", "bob"]);
    let rules = json!([{"paths": ["pkg/geo.py"], "on_conflict": "deny"}, {"paths": ["pkg/report.py"], "on_conflict": "ask"}]);
    local_policy(&net.sb, &json!({ "path_rules": rules }));
    let c = serve(&net.sb, 0);
    let port = c.port;
    let (m1, m2) = (net.machine("m1"), net.machine("m2"));
    let a_dir = net.join(&m1, "a", "alice", port);
    let b_dir = net.join(&m2, "b", "bob", port);
    let a = net.agent(&m1, "sess-alice", &a_dir).env(env::AGENT, "alice");
    let b = net.agent(&m2, "sess-bob", &b_dir).env(env::AGENT, "bob");

    // Bob writes both locked files: his work holds their locks.
    b.read("pkg/geo.py");
    b.edit("pkg/geo.py", AREA_SIG.0, AREA_SIG.1);
    b.read("pkg/report.py");
    b.edit("pkg/report.py", "def summary(w, h):", "def double(w, h):\n    return 2\n\n\ndef summary(w, h):");
    net.settle(&m2, &b_dir);
    // Alice's clone takes the coordinator's news (its locks among them).
    net.settle(&m1, &a_dir);
    let geo = std::fs::read_to_string(a_dir.join("pkg/geo.py")).unwrap();
    let r = a.edit("pkg/geo.py", AREA_SIG.0, "def area(w, h, scale):");
    assert!(r.denied, "a deny rule denies the write: {:?}", r.pre.output);
    let why = r.pre.reason().unwrap_or_default();
    assert!(why.contains("pkg/geo.py is leased by") && why.contains("bob") && why.contains("path rule #0 (pkg/geo.py)"), "{why}");
    assert_eq!(std::fs::read_to_string(a_dir.join("pkg/geo.py")).unwrap(), geo, "nothing written");
    let kept = std::fs::read_dir(a_dir.join(".git/mascc-remote/pre")).map(|d| d.count()).unwrap_or(0);
    assert_eq!(kept, 0, "a denied call leaves no call in flight (which would hold back the automatic sync)");
    let r = a.edit("pkg/report.py", "def summary(w, h):", "def summary(w, h):  # a");
    assert_eq!(r.pre.decision(), Some("ask"), "an ask rule asks: {:?}", r.pre.output);
    assert!(r.pre.reason().unwrap_or_default().contains("pkg/report.py is leased by"), "{:?}", r.pre.reason());
    let r = a.edit("README.md", "# demo", "# demo (a)");
    assert_eq!(r.pre.decision(), None, "an unlocked file is written freely");
    // Bob's own locks don't hold him back.
    let r = b.edit("pkg/geo.py", "return w * h * unit", "return w * h * unit  # b");
    assert_eq!(r.pre.decision(), None, "{:?}", r.pre.output);
    // The coordinator records Alice's denied call as denied.
    net.settle(&m1, &a_dir);
    let denied = net.sb.sql("SELECT status, error FROM call WHERE session_id = 'sess-alice' AND tool_name = 'Edit' ORDER BY id", &[]);
    assert_eq!(denied[0]["status"], json!("denied"), "{denied:?}");
    assert!(denied[0]["error"].as_str().unwrap_or_default().contains("leased by"), "{denied:?}");

    // The coordinator does not answer: the lock can't be checked, and lease.unreachable (allow) lets the write go,
    // with a note.
    drop(c);
    wait_for_outage(&a);
    let r = a.edit("pkg/report.py", "def summary(w, h):", "def summary(w, h):  # a2");
    assert_eq!(r.pre.decision(), None, "allowed: {:?}", r.pre.output);
    assert!(r.context.contains("pkg/report.py may be locked") && r.context.contains("could not be checked") && r.context.contains("lease.unreachable: allow"), "{}", r.context);

    // lease.unreachable: deny, read from the coordinator while it answered, denies instead.
    local_policy(&net.sb, &json!({ "path_rules": rules, "lease": { "unreachable": "deny" } }));
    let c = serve(&net.sb, port);
    net.settle(&m1, &a_dir);
    drop(c);
    wait_for_outage(&a);
    let r = a.edit("README.md", "# demo (a)", "# demo (a2)");
    assert_eq!(r.pre.decision(), None, "an unlocked file is still written: {:?}", r.pre.output);
    let r = a.edit("pkg/geo.py", AREA_SIG.0, "def area(w, h, scale):");
    assert!(r.denied, "denied while it can't be checked: {:?}", r.pre.output);
    assert!(r.pre.reason().unwrap_or_default().contains("lease.unreachable: deny"), "{:?}", r.pre.reason());
}

/// automation.sync auto for a clone of another machine: the coordinator judges, from the clone's published state, that
/// a landing concerns its work; the clone's hook merges it in place at its next step (its forwarding process fetched
/// the target), keeping the uncommitted work, and the agent is told, as on the coordinator's machine.
#[test]
fn the_automatic_sync_merges_the_target_into_a_clone_of_another_machine() {
    let net = Net::new(&["alice", "bob"]);
    // A busy test machine must not run out of the sync's time budget (it would advise instead, as on one machine).
    let c = serve_with(&net.sb, 0, &[("MASCC_SYNC_BUDGET_MS", "30000")]);
    let (m1, m2) = (net.machine("m1"), net.machine("m2"));
    let a_dir = net.join(&m1, "a", "alice", c.port);
    let b_dir = net.join(&m2, "b", "bob", c.port);
    let a = net.agent(&m1, "sess-alice", &a_dir).env(env::AGENT, "alice").env("MASCC_SYNC_BUDGET_MS", "30000");
    let b = net.agent(&m2, "sess-bob", &b_dir).env(env::AGENT, "bob");
    // Alice calls area in uncommitted work; Bob changes area and its caller, and lands.
    a.read("pkg/geo.py");
    a.edit("pkg/report.py", "def summary(w, h):", "def double(w, h):\n    return geo.area(w, h) * 2\n\n\ndef summary(w, h):");
    net.settle(&m1, &a_dir);
    b.read("pkg/geo.py");
    b.edit("pkg/geo.py", AREA_SIG.0, AREA_SIG.1);
    b.edit("pkg/report.py", "str(geo.area(w, h))", "str(geo.area(w, h, 1))");
    commit_all(&b_dir, "bob: unit");
    let (code, r) = net.land(&m2, &b_dir);
    assert_eq!((code, r["result"].as_str()), (land::exit::LANDED, Some(land::LANDED)), "{r:#}");
    let tip = git(&net.sb.main, &["ls-remote", &net.remote, "refs/heads/main"]).split_whitespace().next().unwrap().to_string();

    // Alice works on; within a few steps mascc has merged main into her clone, on her machine.
    let mut told = String::new();
    let deadline = Instant::now() + Duration::from_secs(60);
    while Instant::now() < deadline {
        let r = a.read("README.md");
        told.push_str(&r.context);
        net.settle(&m1, &a_dir);
        if git_ok(&a_dir, &["merge-base", "--is-ancestor", &tip, "HEAD"]) {
            break;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    let events = net.sb.sql("SELECT e.kind, e.detail_json FROM txn_event e JOIN txn t ON t.id = e.txn_id JOIN workspace w ON w.id = t.workspace_id WHERE w.machine = 'm1'", &[]);
    let cache = std::fs::read_to_string(a_dir.join(".git/mascc-remote/news.json")).unwrap_or_default();
    assert!(git_ok(&a_dir, &["merge-base", "--is-ancestor", &tip, "HEAD"]), "main is merged into Alice's clone: {told}\nevents: {events:?}\ncache: {cache}");
    let report = std::fs::read_to_string(a_dir.join("pkg/report.py")).unwrap();
    assert!(report.contains("def double(w, h):\n    return geo.area(w, h) * 2") && report.contains("geo.area(w, h, 1)"), "her uncommitted work is kept: {report}");
    assert!(git(&a_dir, &["status", "--porcelain"]).contains("pkg/report.py"), "and still uncommitted");
    // The coordinator recorded the sync, and Alice is told what to update at her next step.
    let ev = net.sb.sql("SELECT COUNT(*) AS n FROM txn_event e JOIN txn t ON t.id = e.txn_id JOIN workspace w ON w.id = t.workspace_id WHERE w.machine = 'm1' AND e.kind = 'refresh'", &[]);
    assert_eq!(ev[0]["n"], json!(1), "one sync recorded");
    let next = a.read("README.md");
    told.push_str(&next.context);
    assert!(told.contains("merged main"), "Alice is told: {told}");
}

/// [`the_automatic_sync_merges_the_target_into_a_clone_of_another_machine`] with a coordinator whose store refuses
/// every write once it records a sync's merge (`MASCC_TEST_BUSY_AFTER=sync`): the clone's hook made the merge, so
/// the coordinator keeps the refused record (with the message for the clone's agent) and records it at the next
/// forwarded event, once. The agent is told, once, and nothing is merged again.
#[test]
fn a_clones_forwarded_merge_the_store_refused_to_record_is_recorded_later_once() {
    let net = Net::new(&["alice", "bob"]);
    let c = serve_with(&net.sb, 0, &[("MASCC_SYNC_BUDGET_MS", "30000"), (env::TEST_BUSY_AFTER, "sync")]);
    let (m1, m2) = (net.machine("m1"), net.machine("m2"));
    let a_dir = net.join(&m1, "a", "alice", c.port);
    let b_dir = net.join(&m2, "b", "bob", c.port);
    let a = net.agent(&m1, "sess-alice", &a_dir).env(env::AGENT, "alice").env("MASCC_SYNC_BUDGET_MS", "30000");
    let b = net.agent(&m2, "sess-bob", &b_dir).env(env::AGENT, "bob");
    a.read("pkg/geo.py");
    a.edit("pkg/report.py", "def summary(w, h):", "def double(w, h):\n    return geo.area(w, h) * 2\n\n\ndef summary(w, h):");
    net.settle(&m1, &a_dir);
    b.read("pkg/geo.py");
    b.edit("pkg/geo.py", AREA_SIG.0, AREA_SIG.1);
    b.edit("pkg/report.py", "str(geo.area(w, h))", "str(geo.area(w, h, 1))");
    commit_all(&b_dir, "bob: unit");
    let (code, r) = net.land(&m2, &b_dir);
    assert_eq!((code, r["result"].as_str()), (land::exit::LANDED, Some(land::LANDED)), "{r:#}");
    let tip = git(&net.sb.main, &["ls-remote", &net.remote, "refs/heads/main"]).split_whitespace().next().unwrap().to_string();

    let refreshes = || net.sb.sql("SELECT COUNT(*) AS n FROM txn_event e JOIN txn t ON t.id = e.txn_id JOIN workspace w ON w.id = t.workspace_id WHERE w.machine = 'm1' AND e.kind = 'refresh'", &[])[0]["n"].as_i64().unwrap();
    let log = || net.sb.errors_log().unwrap_or_default();
    let refused = "the clone's hook merged main into it; its record and its message are kept, and recorded at a later event";
    // Alice works on until her hook has merged main and the coordinator has been refused its record, then recorded it.
    let mut told = String::new();
    let deadline = Instant::now() + Duration::from_secs(90);
    while Instant::now() < deadline {
        let r = a.read("README.md");
        told.push_str(&r.context);
        net.settle(&m1, &a_dir);
        if git_ok(&a_dir, &["merge-base", "--is-ancestor", &tip, "HEAD"]) && log().contains(refused) && refreshes() > 0 && told.contains("merged main") {
            break;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    assert!(git_ok(&a_dir, &["merge-base", "--is-ancestor", &tip, "HEAD"]), "main is merged into Alice's clone: {told}");
    assert!(log().contains(refused), "the coordinator's store refused the record: {}", log());
    assert_eq!(refreshes(), 1, "the sync is recorded once, at a later event");
    let deferred = net.sb.store_path().parent().unwrap().join("sync-unrecorded");
    assert_eq!(std::fs::read_dir(&deferred).map(|d| d.count()).unwrap_or(0), 0, "nothing left waiting");
    // A few more steps: nothing merged or recorded again, and the agent was told once.
    let head_now = git(&a_dir, &["rev-parse", "HEAD"]);
    for _ in 0..3 {
        told.push_str(&a.read("README.md").context);
        net.settle(&m1, &a_dir);
    }
    assert_eq!(git(&a_dir, &["rev-parse", "HEAD"]), head_now, "nothing merged again");
    assert_eq!(refreshes(), 1, "nothing recorded again");
    assert_eq!(told.matches("mascc merged main").count(), 1, "Alice is told once: {told}");
    let report = std::fs::read_to_string(a_dir.join("pkg/report.py")).unwrap();
    assert!(report.contains("def double(w, h):\n    return geo.area(w, h) * 2"), "her uncommitted work is kept: {report}");
}

/// The sync's events the coordinator recorded for the work in the clone `name` of m1: (kind, reason).
fn sync_events(net: &Net, name: &str) -> Vec<(String, String)> {
    net.sb
        .sql(
            "SELECT e.kind, json_extract(e.detail_json, '$.reason') AS reason FROM txn_event e JOIN txn t ON t.id = e.txn_id JOIN workspace w ON w.id = t.workspace_id
             WHERE w.machine = 'm1' AND w.locator LIKE ? AND e.kind IN ('refresh', 'refresh_skip') ORDER BY e.id",
            &[json!(format!("%/{name}"))],
        )
        .iter()
        .map(|r| (r["kind"].as_str().unwrap_or_default().to_string(), r["reason"].as_str().unwrap_or_default().to_string()))
        .collect()
}

/// Every sync the coordinator judged due for a clone of another machine ends recorded, as on its machine: the merge
/// would conflict (not_clean, and the agent is advised), it would not finish within the time budget (budget), the
/// agent merged main itself first, after a commit of its own (no_change; after a fast-forward its HEAD is main's tip,
/// and no sync is due, as on one machine).
#[test]
fn each_skip_of_a_clone_of_another_machines_sync_is_recorded() {
    let net = Net::new(&["alice", "bob"]);
    let c = serve_with(&net.sb, 0, &[("MASCC_SYNC_BUDGET_MS", "30000")]);
    let (m1, m2) = (net.machine("m1"), net.machine("m2"));
    let dirs: Vec<PathBuf> = ["conflict", "slow", "self"].iter().map(|n| net.join(&m1, n, "alice", c.port)).collect();
    let b_dir = net.join(&m2, "b", "bob", c.port);
    // Each clone's work uses area; "slow" has no time for the merge.
    let agents: Vec<ClaudeAgent> = dirs
        .iter()
        .zip(["conflict", "slow", "self"])
        .map(|(d, n)| {
            let budget = if n == "slow" { "0" } else { "30000" };
            net.agent(&m1, &format!("sess-{n}"), d).env(env::AGENT, n).env("MASCC_SYNC_BUDGET_MS", budget)
        })
        .collect();
    for (a, d) in agents.iter().zip(&dirs) {
        a.read("pkg/geo.py");
        a.edit("pkg/report.py", "def summary(w, h):", "def double(w, h):\n    return geo.area(w, h) * 2\n\n\ndef summary(w, h):");
        net.settle(&m1, d);
    }
    let b = net.agent(&m2, "sess-bob", &b_dir).env(env::AGENT, "bob");
    b.read("pkg/geo.py");
    b.edit("pkg/geo.py", AREA_SIG.0, AREA_SIG.1);
    b.edit("pkg/report.py", "str(geo.area(w, h))", "str(geo.area(w, h, 1))");
    commit_all(&b_dir, "bob: unit");
    let (code, r) = net.land(&m2, &b_dir);
    assert_eq!((code, r["result"].as_str()), (land::exit::LANDED, Some(land::LANDED)), "{r:#}");
    // "conflict" changes the line main changed (uncommitted); "self" merges main itself.
    agents[0].edit("pkg/geo.py", "def area(w, h):", "def area(w, h, scale=1):");
    let tip = git(&net.sb.main, &["ls-remote", &net.remote, "refs/heads/main"]).split_whitespace().next().unwrap().to_string();
    agents[2].commit("self: double");
    agents[2].bash("git fetch && git merge --no-edit origin/main", || {
        git(&dirs[2], &["fetch", "-q", &net.remote, "main"]);
        git(&dirs[2], &["merge", "-q", "--no-edit", "FETCH_HEAD"])
    });
    assert!(git_ok(&dirs[2], &["merge-base", "--is-ancestor", &tip, "HEAD"]));

    let want = [("conflict", "not_clean"), ("slow", "budget"), ("self", "no_change")];
    let mut told = vec![String::new(); 3];
    let deadline = Instant::now() + Duration::from_secs(90);
    let done = |net: &Net| want.iter().all(|(n, r)| sync_events(net, n).iter().any(|e| e.1 == *r));
    while Instant::now() < deadline && !done(&net) {
        for (i, (a, d)) in agents.iter().zip(&dirs).enumerate() {
            told[i].push_str(&a.read("README.md").context);
            net.settle(&m1, d);
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    for (n, r) in want {
        let ev = sync_events(&net, n);
        assert!(ev.iter().any(|e| e.0 == "refresh_skip" && e.1 == r), "{n}: {r} recorded: {ev:?}\ntold: {told:?}");
        assert!(!ev.iter().any(|e| e.0 == "refresh"), "{n}: no merge by mascc: {ev:?}");
    }
    assert!(!git_ok(&dirs[0], &["merge-base", "--is-ancestor", &tip, "HEAD"]), "the conflicting clone is untouched");
    for (a, d) in agents.iter().zip(&dirs).take(1) {
        net.settle(&m1, d);
        told[0].push_str(&a.read("README.md").context);
    }
    assert!(told[0].contains("the merge would conflict"), "the agent is advised: {}", told[0]);
}

/// automation.landing on-done for a clone of another machine: when its session ends, the forwarding process publishes
/// the clone's state and sends the event, and the coordinator lands the committed work (its runner, the landing
/// check there). Work with uncommitted changes is not landed.
#[test]
fn the_on_done_landing_lands_a_clone_of_another_machine_when_its_session_ends() {
    let net = Net::new(&["alice", "bob"]);
    let c = serve_with(&net.sb, 0, &[(env::DAEMON, "sync")]);
    let (m1, m2) = (net.machine("m1"), net.machine("m2"));
    let a_dir = net.join(&m1, "a", "alice", c.port);
    let b_dir = net.join(&m2, "b", "bob", c.port);
    let a = net.agent(&m1, "sess-alice", &a_dir).env(env::AGENT, "alice");
    let b = net.agent(&m2, "sess-bob", &b_dir).env(env::AGENT, "bob");
    let main_tip = || git(&net.sb.main, &["ls-remote", &net.remote, "refs/heads/main"]).split_whitespace().next().unwrap_or_default().to_string();
    let before = main_tip();

    // Bob's work is not committed: his session ends, and nothing lands.
    b.read("pkg/shop.py");
    b.edit("pkg/shop.py", "return \"item\"", "return \"thing\"");
    b.stop();
    net.settle(&m2, &b_dir);
    assert_eq!(main_tip(), before, "uncommitted work is not landed");

    // Alice commits hers and her session ends: it lands.
    a.read("pkg/geo.py");
    a.edit("pkg/geo.py", AREA_SIG.0, AREA_SIG.1);
    a.edit("pkg/report.py", "str(geo.area(w, h))", "str(geo.area(w, h, 1))");
    commit_all(&a_dir, "alice: unit");
    let head = git(&a_dir, &["rev-parse", "HEAD"]);
    a.stop();
    net.settle(&m1, &a_dir);
    let deadline = Instant::now() + Duration::from_secs(30);
    while !git_ok(&net.sb.main, &["merge-base", "--is-ancestor", &head, &main_tip()]) && Instant::now() < deadline {
        let _ = git_ok(&net.sb.main, &["fetch", "-q", &net.remote, "main"]);
        std::thread::sleep(Duration::from_millis(200));
    }
    let _ = git_ok(&net.sb.main, &["fetch", "-q", &net.remote, "main"]);
    assert!(git_ok(&net.sb.main, &["merge-base", "--is-ancestor", &head, &main_tip()]), "Alice's commit is on main");
    let rows = net.sb.sql("SELECT e.detail_json AS d FROM txn_event e JOIN txn t ON t.id = e.txn_id JOIN workspace w ON w.id = t.workspace_id WHERE w.machine = 'm1' AND e.kind = 'auto'", &[]);
    assert_eq!(rows.len(), 1, "{rows:?}");
    let d: Value = serde_json::from_str(rows[0]["d"].as_str().unwrap()).unwrap();
    assert_eq!((d["result"].as_str(), d["done"].as_bool()), (Some("landed"), Some(true)), "{d}");
    let done = net.sb.sql("SELECT COUNT(*) AS n FROM lifecycle WHERE event = 'LandOnDone' AND session_id = 'sess-alice'", &[]);
    assert_eq!(done[0]["n"], json!(1));
}

/// Privacy between users (`warn.other_users`): with `names`, Bob's agent is told which function of which file Alice
/// changed, never her code, in warnings, the uncommitted read and `check --live`; with `none`, nothing of her open work.
/// Another clone of Alice's own sees her code as before. The landing check is not restricted.
#[test]
fn another_users_code_is_shown_by_name_only_or_not_at_all() {
    use mascc_conformance::anomaly_kit::local_policy;
    let net = Net::new(&["alice", "bob"]);
    local_policy(&net.sb, &json!({ "warn": { "other_users": "names" } }));
    let c = serve(&net.sb, 0);
    let (m1, m2, m3) = (net.machine("m1"), net.machine("m2"), net.machine("m3"));
    let a_dir = net.join(&m1, "a", "alice", c.port);
    let b_dir = net.join(&m2, "b", "bob", c.port);
    let a2_dir = net.join(&m3, "a2", "alice", c.port);
    let a = net.agent(&m1, "sess-alice", &a_dir).env(env::AGENT, "alice");
    let b = net.agent(&m2, "sess-bob", &b_dir).env(env::AGENT, "bob");
    let a2 = net.agent(&m3, "sess-alice-2", &a2_dir).env(env::AGENT, "alice-2");
    a.read("pkg/geo.py");
    a.edit("pkg/geo.py", AREA_SIG.0, AREA_SIG.1);
    net.settle(&m1, &a_dir);
    b.read("pkg/geo.py");
    a2.read("pkg/geo.py");
    net.settle(&m2, &b_dir);
    net.settle(&m3, &a2_dir);
    let to_bob = told(&b.read("pkg/report.py"));
    assert!(to_bob.contains("pkg/geo.py") && to_bob.contains("area") && to_bob.contains("alice"), "Bob is told what changed, by name: {to_bob}");
    assert!(!to_bob.contains("def area(w, h, unit)") && !to_bob.contains("w * h * unit") && !to_bob.contains('`'), "and never her code: {to_bob}");
    assert!(to_bob.contains("warn.other_users is names"), "and why: {to_bob}");
    let to_alice = told(&a2.read("pkg/report.py"));
    assert!(to_alice.contains("def area(w, h, unit)"), "Alice's other clone sees her code: {to_alice}");
    // No peek of code Bob was not shown.
    let peeks = net.sb.sql("SELECT COUNT(*) AS n FROM peek p JOIN txn t ON t.id = p.txn_id JOIN workspace w ON w.id = t.workspace_id WHERE w.machine = 'm2'", &[]);
    assert_eq!(peeks[0]["n"], json!(0), "{peeks:?}");

    // The uncommitted read and check --live, read by the coordinator's own user (another user than Alice).
    let main = net.sb.main.clone();
    let diff = net.sb.mascc(&["diff", "--uncommitted", "area"], &main);
    assert_eq!(diff.code, 0, "{}", diff.stderr);
    assert!(diff.stdout.contains("pkg/geo.py") && diff.stdout.contains("not shown") && !diff.stdout.contains("w * h * unit"), "{}", diff.stdout);
    let b_txn = net.sb.sql("SELECT t.id FROM txn t JOIN workspace w ON w.id = t.workspace_id WHERE w.machine = 'm2' AND t.status = 'open'", &[])[0]["id"].as_i64().expect("Bob's work").to_string();
    let findings = |check: &Value| findings_of(check).iter().map(Value::to_string).collect::<Vec<_>>().join("\n");
    let check = net.sb.json_codes(&["check", "--live", "--txn", &b_txn, "--json"], &main, &[0, 1]);
    let text = findings(&check);
    assert!(text.contains("area") && text.contains("not shown") && !text.contains("w * h * unit"), "check --live names her change, without code: {text}");

    // none: nothing of her open work.
    local_policy(&net.sb, &json!({ "warn": { "other_users": "none" } }));
    a.edit("pkg/geo.py", "return w * h * unit", "return w * h * unit * 2");
    net.settle(&m1, &a_dir);
    b.read("pkg/geo.py");
    net.settle(&m2, &b_dir);
    let to_bob = told(&b.read("pkg/report.py"));
    assert!(!to_bob.contains("alice"), "Bob is told nothing of Alice's work: {to_bob}");
    let diff = net.sb.mascc(&["diff", "--uncommitted", "area"], &main);
    assert!(diff.stdout.contains("No other work is changing area"), "{}", diff.stdout);
    let check = net.sb.json_codes(&["check", "--live", "--txn", &b_txn, "--json"], &main, &[0, 1]);
    let text = findings(&check);
    assert!(!text.contains("unit") && !text.contains("alice"), "check --live has nothing of her open work: {text}");
}

/// The coalesced check's runs in the coordinator's state directory (`auto/check-main.log`): their start times.
fn coordinator_checks(net: &Net) -> Vec<i64> {
    let log = net.sb.store_path().parent().expect("the state directory").join("auto").join("check-main.log");
    std::fs::read_to_string(log).unwrap_or_default().lines().filter_map(|l| l.split_whitespace().next()?.parse().ok()).collect()
}

/// A clone of another machine has no store, so its git hooks (installed by `workspace join`) only publish it; the
/// coordinator, seeing its HEAD moved, runs the git hooks' check itself, coalesced with its own, when it has the git
/// hooks (spec/hooks.md). An agent's write that moves no HEAD asks for none.
#[test]
fn a_commit_in_a_clone_of_another_machine_is_checked_by_the_coordinator() {
    let net = Net::new(&["alice"]);
    // The coordinator's git hooks: without them, a commit there runs no check either.
    let setup = net.sb.mascc(&["setup", "--no-hooks", "--git-hooks"], &net.sb.main);
    assert_eq!(setup.code, 0, "{}", setup.stderr);
    let c = serve(&net.sb, 0);
    let m1 = net.machine("m1");
    let dir = net.join(&m1, "a", "alice", c.port);
    for h in ["post-commit", "post-merge", "post-rewrite"] {
        let text = std::fs::read_to_string(dir.join(".git").join("hooks").join(h)).unwrap_or_default();
        assert!(text.contains("check --all --warn --quiet --coalesce"), "join installed {h}: {text}");
    }
    let a = net.agent(&m1, "sess-alice", &dir);
    a.read("pkg/geo.py");
    a.edit("pkg/geo.py", AREA_SIG.0, AREA_SIG.1);
    net.settle(&m1, &dir);
    assert!(coordinator_checks(&net).is_empty(), "a write moved no HEAD: no check ({:?})", coordinator_checks(&net));
    let at = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as i64;
    commit_all(&dir, "alice: area");
    let until = Instant::now() + Duration::from_secs(60);
    while !coordinator_checks(&net).iter().any(|s| *s >= at) {
        assert!(Instant::now() < until, "the coordinator ran no check after the clone's commit: {:?}", coordinator_checks(&net));
        std::thread::sleep(Duration::from_millis(100));
    }
}
