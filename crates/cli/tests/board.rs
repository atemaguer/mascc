//! `mascc board`'s client commands against a served board: `mascc board serve --test` for a project named only by
//! `MASCC_BOARD_PROJECT`, in a temporary directory with no git repository, every command run as the binary, as a user
//! would (spec/cli.md "mascc board").
#![cfg(feature = "board")]

use serde_json::Value;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const PROJECT: &str = "boardcli";

struct Served {
    dir: tempfile::TempDir,
    server: Child,
}

struct Out {
    code: i32,
    stdout: String,
    stderr: String,
}

fn dir() -> tempfile::TempDir {
    // Short, under /tmp: the socket's path must fit in a socket address.
    tempfile::Builder::new().prefix("mbc-").tempdir_in("/tmp").unwrap()
}

fn command(dir: &std::path::Path, project: Option<&str>, args: &[&str]) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_mascc"));
    c.args(args)
        .current_dir(dir)
        .env("MASCC_HOME", dir.join("h"))
        .env("GIT_CEILING_DIRECTORIES", "/tmp")
        .env_remove("MASCC_BOARD_SERVER")
        .env_remove("MASCC_BOARD_PROFILE")
        .env_remove("MASCC_BOARD");
    match project {
        Some(p) => c.env("MASCC_BOARD_PROJECT", p),
        None => c.env_remove("MASCC_BOARD_PROJECT"),
    };
    c
}

fn run(c: &mut Command) -> Out {
    let o = c.stdin(Stdio::null()).output().unwrap();
    Out { code: o.status.code().unwrap_or(-1), stdout: String::from_utf8_lossy(&o.stdout).into(), stderr: String::from_utf8_lossy(&o.stderr).into() }
}

impl Served {
    /// `mascc board serve --test`, the project from `MASCC_BOARD_PROJECT` only.
    fn start() -> Served {
        let dir = dir();
        let server = command(dir.path(), Some(PROJECT), &["board", "serve", "--test"]).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
        let s = Served { dir, server };
        let until = Instant::now() + Duration::from_secs(20);
        while Instant::now() < until {
            if s.mascc(&["board", "open", "--json"]).code == 0 {
                assert!(s.dir.path().join("h/boards").join(PROJECT).join("board.sock").exists());
                return s;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("the board server did not answer");
    }

    fn mascc(&self, args: &[&str]) -> Out {
        run(&mut command(self.dir.path(), Some(PROJECT), args))
    }

    /// `mascc board <args> --json`, which must succeed: its answer.
    fn board(&self, args: &[&str]) -> Value {
        let mut v = vec!["board"];
        v.extend_from_slice(args);
        v.push("--json");
        let o = self.mascc(&v);
        assert_eq!(o.code, 0, "mascc {v:?}: {}{}", o.stdout, o.stderr);
        serde_json::from_str(o.stdout.trim()).unwrap_or_else(|e| panic!("{e}: {}", o.stdout))
    }

    fn post(&self, channel: &str, text: &str) -> String {
        self.board(&["post", channel, text])["item"]["id"].as_str().unwrap().to_string()
    }
}

impl Drop for Served {
    fn drop(&mut self) {
        unsafe { libc::kill(self.server.id() as libc::pid_t, libc::SIGTERM) };
        let _ = self.server.wait();
    }
}

fn texts(v: &Value) -> Vec<String> {
    v["items"].as_array().unwrap().iter().map(|i| i["text"].as_str().unwrap().to_string()).collect()
}

#[test]
fn get_returns_one_item_by_its_id() {
    let s = Served::start();
    let root = s.post("dev", "the root");
    let reply = s.board(&["reply", &root, "a reply"])["item"]["id"].as_str().unwrap().to_string();
    let got = s.board(&["get", &reply]);
    assert_eq!(got["item"]["id"], reply.as_str());
    assert_eq!(got["item"]["text"], "a reply");
    assert_eq!(s.board(&["get", &root])["item"]["text"], "the root");
    // Human output: the item's line.
    let o = s.mascc(&["board", "get", &root]);
    assert!(o.code == 0 && o.stdout.contains(&root) && o.stdout.contains("the root"), "{}{}", o.stdout, o.stderr);
    // Unknown: not-found, exit 1. No id: usage, exit 2.
    let o = s.mascc(&["board", "get", "nothing", "--json"]);
    assert_eq!(o.code, 1, "{}", o.stdout);
    assert_eq!(serde_json::from_str::<Value>(o.stdout.trim()).unwrap()["error"]["code"], "not-found");
    assert_eq!(s.mascc(&["board", "get"]).code, 2);
}

#[test]
fn read_from_start_gives_the_oldest_items() {
    let s = Served::start();
    for n in 1..=5 {
        s.post("dev", &format!("m{n}"));
    }
    let newest = s.board(&["read", "dev", "--limit", "2"]);
    assert_eq!(texts(&newest), ["m4", "m5"]);
    let oldest = s.board(&["read", "dev", "--limit", "2", "--from-start"]);
    assert_eq!(texts(&oldest), ["m1", "m2"]);
    assert_eq!(oldest["more"], true);
    // With a cursor: invalid.
    let cursor = newest["header"]["cursor"].as_str().unwrap().to_string();
    let o = s.mascc(&["board", "read", "dev", "--from-start", "--after", &cursor, "--json"]);
    assert_ne!(o.code, 0, "{}", o.stdout);
    assert_eq!(serde_json::from_str::<Value>(o.stdout.trim()).unwrap()["error"]["code"], "invalid");
}

#[test]
fn threads_pages_with_before() {
    let s = Served::start();
    for n in 1..=3 {
        s.post("dev", &format!("t{n}"));
    }
    let roots = |v: &Value| v["threads"].as_array().unwrap().iter().map(|t| t["root"]["text"].as_str().unwrap().to_string()).collect::<Vec<_>>();
    let first = s.board(&["threads", "dev", "--limit", "2"]);
    assert_eq!(roots(&first), ["t3", "t2"]);
    assert_eq!(first["more"], true);
    let next = first["next"].as_str().unwrap().to_string();
    assert!(!next.is_empty());
    let second = s.board(&["threads", "dev", "--limit", "2", "--before", &next]);
    assert_eq!(roots(&second), ["t1"]);
    assert_eq!(second["more"], false);
    // Human output says how to get the next page.
    let o = s.mascc(&["board", "threads", "dev", "--limit", "2"]);
    assert!(o.code == 0 && o.stdout.contains(&format!("--before {next}")), "{}{}", o.stdout, o.stderr);
}

#[test]
fn serve_needs_a_project_from_the_flag_or_the_variable() {
    let d = dir();
    let o = run(&mut command(d.path(), None, &["board", "serve", "--test"]));
    assert_eq!(o.code, 2, "{}", o.stderr);
    assert!(o.stderr.contains("MASCC_BOARD_PROJECT"), "{}", o.stderr);
    // The flag wins over the variable: a malformed variable is not looked at when --project is given.
    let o = run(&mut command(d.path(), Some("Bad Name"), &["board", "serve", "--project", "good", "--key-init"]));
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(d.path().join("h/boards/good").exists());
    assert!(!d.path().join("h/boards/Bad Name").exists());
    // The variable alone names it.
    let o = run(&mut command(d.path(), Some("fromenv"), &["board", "serve", "--key-init"]));
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(d.path().join("h/boards/fromenv").exists());
}

/// spec/board.md §2.12: `mascc board delete <board>` deletes the board with everything in it, without opening it
/// first (an Open would make a board that is not there); again, it changes nothing; the name is free again.
#[test]
fn delete_removes_a_board_and_frees_its_name() {
    let s = Served::start();
    let on = |args: &[&str]| -> Value {
        let mut v = args.to_vec();
        v.extend_from_slice(&["--board", "side"]);
        s.board(&v)
    };
    let root = on(&["post", "dev", "on side"])["item"]["id"].as_str().unwrap().to_string();
    let main = s.post("dev", "on main");
    let d = s.board(&["delete", "side"]);
    assert_eq!((d["deleted"].as_bool(), d["board"].as_str()), (Some(true), Some("side")), "{d}");
    assert_eq!(s.board(&["delete", "side"])["deleted"], false, "again: nothing to delete");
    assert_eq!(s.board(&["delete", "never"])["deleted"], false, "a board never made is not made by it");
    // A call on the deleted board (not an Open, which would make it again) fails not-found.
    let o = s.mascc(&["board", "get", &root, "--board", "side", "--json"]);
    assert_eq!(o.code, 1, "{}{}", o.stdout, o.stderr);
    assert_eq!(serde_json::from_str::<Value>(o.stdout.trim()).unwrap()["error"]["code"], "not-found");
    assert_eq!(s.board(&["get", &main])["item"]["text"], "on main", "the other boards stay");
    // The name is free again: an Open makes an empty board.
    assert_eq!(on(&["channels"])["channels"].as_array().unwrap().len(), 0);
    // Human output, and wrong usage: no board, or --board naming another.
    let o = s.mascc(&["board", "delete", "side"]);
    assert!(o.code == 0 && o.stdout.contains("deleted the board side"), "{}{}", o.stdout, o.stderr);
    assert_eq!(s.mascc(&["board", "delete"]).code, 2);
    assert_eq!(s.mascc(&["board", "delete", "side", "--board", "other"]).code, 2);
}
