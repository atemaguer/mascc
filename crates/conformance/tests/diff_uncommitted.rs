//! Conformance: `mascc diff --uncommitted <file | symbol>` as a command: a unified diff in git's format of each peer's
//! unlanded version, against the integration branch or (--against workspace) this workspace; one section per peer,
//! headed by the work's plain name (no store ids); a symbol as its changed hunks only (`path:symbol` for one file's);
//! --from to keep one work, and without a path the list of its changed files; --stat (as git prints it), --name-only,
//! --json; errors that say what to do. diff.rs has what a look means for landing (nothing).

use std::fs;
use std::path::Path;

use mascc_conformance::*;
use regex::Regex;
use serde_json::Value;

const GEOMETRY: &str = "def area(width, height):\n    return width * height\n\n\ndef perimeter(width, height):\n    return 2 * (width + height)\n";

fn write(sb: &Sandbox, session: &str, wt: impl AsRef<Path>, rel: &str, content: &str) -> CallResult {
    ClaudeAgent::new(sb, session, wt.as_ref()).write(rel, content)
}

/// a and c change geometry.py, not landed; b reads.
fn peers() -> Sandbox {
    let sb = Sandbox::with(RepoOptions::new().files(&[("src/geometry.py", GEOMETRY)]).workspaces(&["a", "b", "c"]));
    write(&sb, "alice", sb.wt("a"), "src/geometry.py", &GEOMETRY.replace("def area(width, height):", "def area(width, height, unit):"));
    write(&sb, "carol", sb.wt("c"), "src/geometry.py", &GEOMETRY.replace("return 2 * (width + height)", "return 2 * width + 2 * height"));
    sb
}

fn diff(sb: &Sandbox, cwd: impl AsRef<Path>, args: &[&str]) -> Run {
    sb.mascc(&argv![cmd::PEEK, args], cwd)
}

fn re(s: &str) -> Regex {
    Regex::new(s).unwrap()
}

#[track_caller]
fn assert_match(text: &str, pattern: &str) {
    assert!(re(pattern).is_match(text), "/{pattern}/ does not match:\n{text}");
}

#[track_caller]
fn assert_no_match(text: &str, pattern: &str) {
    assert!(!re(pattern).is_match(text), "/{pattern}/ matches:\n{text}");
}

/// The sections of the output: split at each blank line followed by a work's header (`wt-`).
fn split_sections(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0;
    for (i, _) in text.match_indices("\n\nwt-") {
        out.push(&text[start..=i]);
        start = i + 2;
    }
    out.push(&text[start..]);
    out
}

// TS: 'a file: one section per peer, each a git diff against the integration branch, that git applies'
#[test]
fn a_file_one_section_per_peer_each_a_git_diff_against_the_integration_branch_that_git_applies() {
    let sb = peers();
    let out = diff(&sb, sb.wt("b"), &["src/geometry.py"]);
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert_match(&out.stdout, r"^src/geometry\.py: 2 other works change it, not landed yet\. Diffs against main\.\n");
    assert_no_match(&out.stdout, r"txn #|agent alice");
    let sections: Vec<&str> = split_sections(&out.stdout).into_iter().skip(1).collect();
    assert_eq!(sections.len(), 2);
    assert_match(sections[0], r"^wt-a \(branch a\): uncommitted; changed [^\n]*\n");
    assert_match(
        sections[0],
        r"\ndiff --git a/src/geometry\.py b/src/geometry\.py\n--- a/src/geometry\.py\n\+\+\+ b/src/geometry\.py\n@@ -1,4 \+1,4 @@\n-def area\(width, height\):\n\+def area\(width, height, unit\):\n",
    );
    assert_match(sections[1], r"^wt-c \(branch c\).*\n(?s:.*)\n-    return 2 \* \(width \+ height\)\n\+    return 2 \* width \+ 2 \* height\n$");
    // The diff applies to the integration branch's file.
    let patch = &sections[0][sections[0].find("diff --git").unwrap()..];
    let dir = tempfile::Builder::new().prefix("mascc-conf-apply-").tempdir().unwrap();
    fs::create_dir(dir.path().join("src")).unwrap();
    fs::write(dir.path().join("src/geometry.py"), GEOMETRY).unwrap();
    let r = process::spawn(&argv!["git", "apply", "--unsafe-paths", "--directory=.", "-"], dir.path(), Some(patch), None);
    assert_eq!(r.code, 0, "git apply: {}", r.stderr);
    assert_eq!(fs::read_to_string(dir.path().join("src/geometry.py")).unwrap(), sb.read_file(sb.wt("a"), "src/geometry.py"));
}

#[test]
fn a_symbol_its_hunks_only_peers_that_only_changed_other_symbols_are_left_out() {
    let sb = peers();
    let out = diff(&sb, sb.wt("b"), &["area"]);
    assert_match(&out.stdout, r"^area: 1 other work changes it, not landed yet\.");
    assert_match(&out.stdout, r"\nwt-a \(branch a\): uncommitted; changed [^\n]*\narea \(src/geometry\.py, lines 1–2 in their copy\): 1 hunk\n");
    assert_match(&out.stdout, r"\n@@ -1,2 \+1,2 @@\n-def area\(width, height\):\n\+def area\(width, height, unit\):\n {5}return width \* height\n$");
    assert_no_match(&out.stdout, "perimeter|carol|diff --git");
}

/// A long function changed in one line: only that hunk, with 3 lines of context (or --context).
#[test]
fn a_long_symbol_shows_only_its_changed_lines_with_context() {
    let body: String = (1..=40).map(|i| format!("    x{i} = {i}\n")).collect();
    let long = format!("def big(a):\n{body}    return a\n");
    let sb = Sandbox::with(RepoOptions::new().files(&[("src/big.py", long.as_str())]).workspaces(&["a", "b"]));
    write(&sb, "alice", sb.wt("a"), "src/big.py", &long.replace("    x20 = 20\n", "    x20 = 2000\n"));
    let out = diff(&sb, sb.wt("b"), &["big"]);
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert_match(&out.stdout, r"big \(src/big\.py, lines 1–42 in their copy\): 1 hunk\n@@ -18,7 \+18,7 @@\n     x17 = 17\n");
    assert_match(&out.stdout, r"-    x20 = 20\n\+    x20 = 2000\n");
    assert_no_match(&out.stdout, r"x16 = 16|x24 = 24|def big");
    let wide = diff(&sb, sb.wt("b"), &["big", "--context", "5"]).stdout;
    assert_match(&wide, r"@@ -16,11 \+16,11 @@\n");
    assert_eq!(diff(&sb, sb.wt("b"), &["big", "--context", "x"]).code, 1);
}

/// `path:symbol` names one file's symbol; a bare name may be any file's.
#[test]
fn path_colon_symbol_names_the_symbol_of_one_file() {
    let other = "def area(r):\n    return 3 * r * r\n";
    let sb = Sandbox::with(RepoOptions::new().files(&[("src/geometry.py", GEOMETRY), ("src/circle.py", other)]).workspaces(&["a", "b"]));
    write(&sb, "alice", sb.wt("a"), "src/geometry.py", &GEOMETRY.replace("def area(width, height):", "def area(width, height, unit):"));
    write(&sb, "alice", sb.wt("a"), "src/circle.py", &other.replace("3 * r", "3.14 * r"));
    let both = diff(&sb, sb.wt("b"), &["area"]).stdout;
    assert_match(&both, r"area \(src/circle\.py");
    assert_match(&both, r"area \(src/geometry\.py");
    let one = diff(&sb, sb.wt("b"), &["src/geometry.py:area"]);
    assert_eq!(one.code, 0, "{}", one.stderr);
    assert_match(&one.stdout, r"^src/geometry\.py:area: 1 other work changes it");
    assert_match(&one.stdout, r"area \(src/geometry\.py");
    assert_no_match(&one.stdout, r"circle");
    // From a subdirectory: the path is relative to it.
    let rel = diff(&sb, sb.wt("b").join("src"), &["circle.py:area"]).stdout;
    assert_match(&rel, r"area \(src/circle\.py");
    assert_no_match(&rel, r"geometry");
}

/// --from keeps one work; without a path, it lists the files that work changed, with their lines.
#[test]
fn from_one_work_its_files_with_lines_or_its_change_to_a_path() {
    let sb = peers();
    write(&sb, "alice", sb.wt("a"), "README.md", "# demo\n\nmore\n");
    let list = diff(&sb, sb.wt("b"), &["--from", "wt-a"]);
    assert_eq!(list.code, 0, "{}", list.stderr);
    assert_match(&list.stdout, r"^wt-a \(branch a\): uncommitted; changed [^\n]*; 2 files\n");
    assert_match(&list.stdout, r"\nREADME\.md:1-3 \(\+3 -0\)\n");
    assert_match(&list.stdout, r"\nsrc/geometry\.py:1 \(\+1 -1\)\n");
    assert_match(&list.stdout, r"`mascc diff --uncommitted <path> --from a`\n$");
    assert_no_match(&list.stdout, r"txn #|wt-c|carol");
    // By branch too, and the same with --uncommitted; with a path, only that work's hunks.
    assert_eq!(diff(&sb, sb.wt("b"), &["--uncommitted", "--from", "a"]).stdout, list.stdout);
    let one = diff(&sb, sb.wt("b"), &["--uncommitted", "src/geometry.py", "--from", "c"]).stdout;
    assert_match(&one, r"^src/geometry\.py: 1 other work changes it");
    assert_match(&one, r"\nwt-c \(branch c\)");
    assert_no_match(&one, r"wt-a");
    let json: Value = serde_json::from_str(&diff(&sb, sb.wt("b"), &["--from", "wt-a", "--json"]).stdout).unwrap();
    let files = json["works"][0]["files"].as_array().unwrap();
    assert_eq!(files.len(), 2);
    assert_eq!(files[1]["path"], "src/geometry.py");
    assert_eq!(files[1]["lines"], serde_json::json!([[1, 1]]));
    // A name that matches no work: what the open works are.
    let none = diff(&sb, sb.wt("b"), &["--from", "nobody"]);
    assert_eq!(none.code, 1);
    assert_match(&none.stderr, r"no other open work matches 'nobody' .*: the other open works: wt-a \(branch a\); wt-c \(branch c\)");
}

/// No store ids unless --verbose; errors say what to do.
#[test]
fn plain_headers_store_ids_only_with_verbose_and_errors_say_what_to_do() {
    let sb = peers();
    let plain = diff(&sb, sb.wt("b"), &["area"]).stdout;
    assert_no_match(&plain, r"txn #|agent alice");
    let verbose = diff(&sb, sb.wt("b"), &["area", "--verbose"]).stdout;
    assert_match(&verbose, r"wt-a \(branch a\) \[txn #\d+; agent alice \(workspace wt-a, branch a\)\]: uncommitted");
    let none = diff(&sb, sb.wt("b"), &["--uncommitted"]);
    assert_eq!(none.code, 1);
    assert_match(&none.stderr, r"give a path or symbol \(`path:symbol` for a symbol of one file\), or --from <work> for all of one work's changes; the other open works: wt-a \(branch a\); wt-c \(branch c\)");
    let help = diff(&sb, sb.wt("b"), &["--help"]).stdout;
    let top: Vec<&str> = help.lines().take(9).collect();
    assert!(top.iter().any(|l| l.contains("mascc diff --uncommitted src/geo.py:area")), "{help}");
    assert!(top.iter().any(|l| l.contains("mascc diff --from")), "{help}");
}

// TS: '--against workspace: compared with your own copy'
#[test]
fn against_workspace_compared_with_your_own_copy() {
    let sb = peers();
    // b already has alice's change (it copied it): nothing differs from b's workspace for alice; carol's diff counts both.
    fs::write(sb.wt("b").join("src/geometry.py"), sb.read_file(sb.wt("a"), "src/geometry.py")).unwrap();
    let out = diff(&sb, sb.wt("b"), &["src/geometry.py", "--against", "workspace"]);
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert_match(&out.stdout, r"Diffs against your workspace\.\n\nwt-a \(branch a\): [^\n]*\n\(no difference from your workspace\)");
    assert_match(&out.stdout, r"wt-c \(branch c\): [^\n]*\n(?s:.*)-def area\(width, height, unit\):\n\+def area\(width, height\):");
    assert_eq!(diff(&sb, sb.wt("b"), &["area", "--against", "branch"]).code, 1);
}

// TS: '--stat, --name-only and --json'
#[test]
fn stat_name_only_and_json() {
    let sb = peers();
    let stat = diff(&sb, sb.wt("b"), &["src/geometry.py", "--stat"]).stdout;
    assert_match(&stat, r"wt-a \(branch a\): [^\n]*\n src/geometry\.py \| 2 \+-\n 1 file changed, 1 insertion\(\+\), 1 deletion\(-\)\n");
    assert_no_match(&stat, "@@");
    let names = diff(&sb, sb.wt("b"), &["src/geometry.py", "--name-only"]).stdout;
    assert_match(&names, r"wt-a \(branch a\): [^\n]*\nsrc/geometry\.py\n");
    assert_no_match(&names, r"@@|\|");
    assert_eq!(diff(&sb, sb.wt("b"), &["x", "--stat", "--name-only"]).code, 1);
    let json: Value = serde_json::from_str(&diff(&sb, sb.wt("b"), &["src/geometry.py", "--json"]).stdout).unwrap();
    assert_eq!(json["against"], "integration");
    let peers = json["peers"].as_array().unwrap();
    assert_eq!(peers.len(), 2);
    assert_eq!(peers[0]["against"], "main");
    assert_match(peers[0]["diff"].as_str().unwrap(), r"^diff --git a/src/geometry\.py b/src/geometry\.py\n");
    assert_eq!((peers[0]["insertions"].clone(), peers[0]["deletions"].clone()), (Value::from(1), Value::from(1)));
    assert!(peers[0]["work"]["txnId"].as_i64().unwrap() > 0, "--json keeps the store ids");
    assert_eq!(peers[0]["name"], "wt-a (branch a)");
    assert_eq!(git(sb.wt("a"), &["status", "--porcelain"]), "M src/geometry.py", "nothing changed in their workspace");
}

// TS: '--stat as git prints it'
#[test]
fn stat_as_git_prints_it() {
    let sb = Sandbox::with(RepoOptions::new().files(&[("src/app.py", "a\nb\nc\n")]).workspaces(&["a", "b"]));
    write(&sb, "alice", sb.wt("a"), "src/app.py", "a\nB\nc\nd\n");
    let stat = diff(&sb, sb.wt("b"), &["src/app.py", "--stat"]);
    assert_eq!(stat.code, 0, "{}", stat.stderr);
    let expected = " src/app.py | 3 ++-\n 1 file changed, 2 insertions(+), 1 deletion(-)\n";
    let git_stat = process::spawn(&argv!["git", "diff", "--stat", "main", "--", "src/app.py"], &sb.wt("a"), None, None);
    assert_eq!(git_stat.code, 0, "{}", git_stat.stderr);
    assert_eq!(git_stat.stdout, expected, "git's own --stat of the change");
    assert!(stat.stdout.contains(&format!("\n{expected}")), "{}", stat.stdout);
}
