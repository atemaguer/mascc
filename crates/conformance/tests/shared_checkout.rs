//! Conformance: landing into a target that is checked out in a shared, sometimes dirty checkout (an
//! embedder's base checkout): uncommitted files there are left alone, the index stays in step with HEAD for the files a
//! landing changes, a dirty file in the way is reported, and two landings at the same moment both end right.

use std::sync::{Arc, Barrier};

use mascc_conformance::process::spawn;
use mascc_conformance::scenario::commit_all;
use mascc_conformance::*;
use serde_json::Value;

const FILES: &[(&str, &str)] = &[("catalog.js", "export const items = [\n  \"start\",\n];\n"), ("runtime.txt", "runtime 0\n"), ("README.md", "# demo\n")];

fn status(cwd: &std::path::Path) -> Vec<String> {
    let mut s: Vec<String> = git(cwd, &["status", "--porcelain", "--untracked-files=all"]).lines().map(|l| l.trim().to_string()).collect();
    s.sort();
    s
}

/// The base checkout as an embedder's runtime leaves it: an untracked document and a tracked file changed, neither committed.
fn dirty_runtime(sb: &Sandbox, round: usize) {
    sb.write_file(&sb.main, "document.md", &format!("# notes {round}\n"));
    sb.write_file(&sb.main, "runtime.txt", &format!("runtime {round}\n"));
}

fn land_json(r: &process::Run) -> Value {
    serde_json::from_str::<Value>(&r.stdout).ok().and_then(|v| v["results"].get(0).cloned()).unwrap_or(Value::Null)
}

/// Two `mascc land` processes started at the same moment, from two workspaces.
fn land_together(sb: &Sandbox, a: &std::path::Path, b: &std::path::Path) -> (process::Run, process::Run) {
    let env = sb.process_env(&[]);
    let barrier = Arc::new(Barrier::new(2));
    let run = |cwd: std::path::PathBuf| {
        let (env, bin, barrier) = (env.clone(), sb.bin.clone(), barrier.clone());
        std::thread::spawn(move || {
            barrier.wait();
            spawn(&argv![&bin, cmd::LAND, "--json", "--max-attempts", "10"], &cwd, None, Some(&env))
        })
    };
    let (ta, tb) = (run(a.to_path_buf()), run(b.to_path_buf()));
    (ta.join().unwrap(), tb.join().unwrap())
}

#[test]
fn concurrent_landings_into_a_dirty_checked_out_target_both_land_and_leave_the_checkout_in_step() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES));
    let rounds = 12;
    for round in 1..=rounds {
        dirty_runtime(&sb, round);
        // alice changes a file main has; bob adds one. No hook sees either.
        let catalog = sb.read_file(sb.wt("a"), "catalog.js").replace("];", &format!("  \"item {round}\",\n];"));
        sb.write_file(sb.wt("a"), "catalog.js", &catalog);
        commit_all(sb.wt("a"), &format!("alice {round}"));
        sb.write_file(sb.wt("b"), &format!("discount{round}.js"), &format!("export const d{round} = {round};\n"));
        commit_all(sb.wt("b"), &format!("bob {round}"));

        let (ra, rb) = land_together(&sb, &sb.wt("a"), &sb.wt("b"));
        for (who, r) in [("alice", &ra), ("bob", &rb)] {
            let res = land_json(r);
            assert_eq!(res["result"], "landed", "round {round}, {who}: exit {} {}{}", r.code, r.stdout, r.stderr);
        }
        // Both changes are on main, and the checkout has them, in its index and its files.
        assert!(git(&sb.main, &["show", "main:catalog.js"]).contains(&format!("item {round}")), "round {round}");
        assert_eq!(git(&sb.main, &["show", &format!("main:discount{round}.js")]), format!("export const d{round} = {round};"));
        assert_eq!(sb.read_file(&sb.main, "catalog.js"), git(&sb.main, &["show", "HEAD:catalog.js"]) + "\n", "round {round}: the checkout's file follows");
        assert!(git_ok(&sb.main, &["diff", "--cached", "--quiet"]), "round {round}: the index is HEAD's: {:?}", status(&sb.main));
        // Only the runtime's own uncommitted files are left, untouched.
        assert_eq!(status(&sb.main), vec!["?? document.md".to_string(), "M runtime.txt".to_string()], "round {round}");
        assert_eq!(sb.read_file(&sb.main, "runtime.txt"), format!("runtime {round}\n"));
        assert_eq!(sb.read_file(&sb.main, "document.md"), format!("# notes {round}\n"));
        // The next round's work starts from the new main.
        for ws in ["a", "b"] {
            git(sb.wt(ws), &["merge", "-q", "main"]);
        }
    }
}

/// A landing into a checked-out main whose checkout has `file` dirty (`mine`, its uncommitted content), in the way of
/// the landing. With only git worktrees, main is the checkout's branch: the landing is rejected and names the file,
/// and nothing moves. With clones, the target is the branch of the shared remote: the landing lands there, and the
/// main checkout, which can't follow without overwriting the file, is left as it is (its branch, index and file), and
/// the error log says so; it follows at a later landing.
fn dirty_in_the_way(sb: &Sandbox, file: &str, mine: &str) {
    let before = git(&sb.main, &["rev-parse", "main"]);
    let r = sb.mascc(&argv![cmd::LAND, "--json"], sb.wt("a"));
    let res = land_json(&r);
    if kinds::with_clones() {
        assert_eq!(res["result"], "landed", "{}{}", r.stdout, r.stderr);
        assert_eq!(git(&sb.main, &["rev-parse", "main"]), before, "the main checkout did not follow over the uncommitted file");
        let log = sb.errors_log().unwrap_or_default();
        assert!(log.contains("did not follow") && log.contains(file), "{log}");
    } else {
        assert_eq!(res["result"], "rejected", "{}{}", r.stdout, r.stderr);
        let reason = res["reason"].as_str().unwrap_or("");
        assert!(reason.contains(file) && reason.contains("uncommitted"), "{reason}");
        assert_eq!(git(&sb.main, &["rev-parse", "main"]), before, "main did not move");
    }
    assert_eq!(sb.read_file(&sb.main, file), mine, "the uncommitted file is kept");
    assert!(git_ok(&sb.main, &["diff", "--cached", "--quiet"]), "the index is HEAD's");
}

#[test]
fn a_dirty_file_in_the_way_rejects_the_landing_and_names_it_and_nothing_moves() {
    let sb = Sandbox::with(RepoOptions::new().files(FILES));
    let mine = "export const items = [\n  \"start\",\n  \"edited by hand\",\n];\n";
    sb.write_file(&sb.main, "catalog.js", mine);
    sb.write_file(sb.wt("a"), "catalog.js", "export const items = [\n  \"start\",\n  \"alice\",\n];\n");
    commit_all(sb.wt("a"), "alice");
    dirty_in_the_way(&sb, "catalog.js", mine);

    // An untracked file where the landing adds one is in the way too.
    let sb = Sandbox::with(RepoOptions::new().files(FILES));
    sb.write_file(&sb.main, "new.js", "mine\n");
    sb.write_file(sb.wt("a"), "new.js", "theirs\n");
    commit_all(sb.wt("a"), "alice: new");
    dirty_in_the_way(&sb, "new.js", "mine\n");
}
