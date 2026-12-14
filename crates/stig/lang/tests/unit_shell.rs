//! Shell analysis: analyze_shell, lex-based argv forms, commands, robustness, parse_search_output.

use mascc_stig_lang::shell::{analyze_shell, parse_search_output, Command, ShellAnalysis};
use serde_json::{json, Value};

/// test/shell.test.ts CASES, as JSON: [command, expected subset of {reads, searches, writes, opaque}].
const CASES: &str = r##"[
["sed -n '1,220p' src/app.py && printf '\\n--- src/util.py ---\\n' && sed -n '1,220p' src/util.py && printf '\\n--- foo usages ---\\n' && rg -n --hidden --glob '!.git' '\\bfoo\\b' .", {"reads": [{"path": "src/app.py", "range": {"lines": [1, 220]}}, {"path": "src/util.py", "range": {"lines": [1, 220]}}], "searches": [{"tool": "Grep", "pattern": "\\bfoo\\b", "paths": ["."], "glob": null, "type": null, "i": false, "fixed": false, "output_mode": "content"}], "writes": [], "opaque": false}],
["cat src/a.py", {"reads": [{"path": "src/a.py", "range": "whole"}], "opaque": false}],
["cat a.txt b.txt", {"reads": [{"path": "a.txt", "range": "whole"}, {"path": "b.txt", "range": "whole"}]}],
["nl -ba src/a.py", {"reads": [{"path": "src/a.py", "range": "whole"}]}],
["wc -l src/a.py", {"reads": [{"path": "src/a.py", "range": "whole"}]}],
["bat --style=plain src/a.py", {"reads": [{"path": "src/a.py", "range": "whole"}]}],
["less README.md", {"reads": [{"path": "README.md", "range": "whole"}]}],
["head src/a.py", {"reads": [{"path": "src/a.py", "range": {"head": 10}}]}],
["head -n 50 src/a.py", {"reads": [{"path": "src/a.py", "range": {"head": 50}}]}],
["head -20 src/a.py", {"reads": [{"path": "src/a.py", "range": {"head": 20}}]}],
["head --lines=5 src/a.py", {"reads": [{"path": "src/a.py", "range": {"head": 5}}]}],
["tail -n 30 log.txt", {"reads": [{"path": "log.txt", "range": {"tail": 30}}]}],
["tail -n +100 src/a.py", {"reads": [{"path": "src/a.py", "range": {"lines": [100, 1000000000]}}]}],
["head -c 100 bin.dat", {"reads": [{"path": "bin.dat", "range": "whole"}]}],
["sed -n '12,40p' src/a.py", {"reads": [{"path": "src/a.py", "range": {"lines": [12, 40]}}]}],
["sed -n '5p' src/a.py", {"reads": [{"path": "src/a.py", "range": {"lines": [5, 5]}}]}],
["sed -n -e '1,3p' -e '10,12p' f.py", {"reads": [{"path": "f.py", "range": {"lines": [1, 3]}}, {"path": "f.py", "range": {"lines": [10, 12]}}]}],
["sed -n '1,3p;8p' f.py", {"reads": [{"path": "f.py", "range": {"lines": [1, 3]}}, {"path": "f.py", "range": {"lines": [8, 8]}}]}],
["sed -n '/def foo/,/^$/p' f.py", {"reads": [{"path": "f.py", "range": "whole"}]}],
["sed 's/a/b/' f.py", {"reads": [{"path": "f.py", "range": "whole"}], "writes": []}],
["sed -i 's/foo/bar/g' src/a.py src/b.py", {"reads": [], "writes": [{"path": "src/a.py", "kind": "modify"}, {"path": "src/b.py", "kind": "modify"}]}],
["sed -i '' 's/foo/bar/' src/a.py", {"writes": [{"path": "src/a.py", "kind": "modify"}]}],
["awk 'NR>=10 && NR<=20' f.py", {"reads": [{"path": "f.py", "range": {"lines": [10, 20]}}]}],
["awk 'NR==7' f.py", {"reads": [{"path": "f.py", "range": {"lines": [7, 7]}}]}],
["awk -F: '{print $1}' /etc/passwd", {"reads": [{"path": "/etc/passwd", "range": "whole"}]}],
["rg foo", {"searches": [{"tool": "Grep", "pattern": "foo", "paths": ["."], "glob": null, "type": null, "i": false, "fixed": false, "output_mode": "content"}]}],
["rg -n \"def foo\" src", {"searches": [{"tool": "Grep", "pattern": "def foo", "paths": ["src"], "glob": null, "type": null, "i": false, "fixed": false, "output_mode": "content"}]}],
["rg -l foo src tests", {"searches": [{"tool": "Grep", "pattern": "foo", "paths": ["src", "tests"], "glob": null, "type": null, "i": false, "fixed": false, "output_mode": "files_with_matches"}]}],
["rg -i -F \"a.b\" .", {"searches": [{"tool": "Grep", "pattern": "a.b", "paths": ["."], "glob": null, "type": null, "i": true, "fixed": true, "output_mode": "content"}]}],
["rg -t py -g \"*.py\" foo", {"searches": [{"tool": "Grep", "pattern": "foo", "paths": ["."], "glob": "*.py", "type": "py", "i": false, "fixed": false, "output_mode": "content"}]}],
["rg --glob=!vendor --glob=src/** foo", {"searches": [{"tool": "Grep", "pattern": "foo", "paths": ["."], "glob": "src/**", "type": null, "i": false, "fixed": false, "output_mode": "content"}]}],
["rg -c foo", {"searches": [{"tool": "Grep", "pattern": "foo", "paths": ["."], "glob": null, "type": null, "i": false, "fixed": false, "output_mode": "count"}]}],
["rg -e foo -e bar src", {"searches": [{"tool": "Grep", "pattern": "foo", "paths": ["src"], "glob": null, "type": null, "i": false, "fixed": false, "output_mode": "content"}]}],
["rg -C 3 foo src", {"searches": [{"tool": "Grep", "pattern": "foo", "paths": ["src"], "glob": null, "type": null, "i": false, "fixed": false, "output_mode": "content"}]}],
["grep -rn \"foo(\" src/", {"searches": [{"tool": "Grep", "pattern": "foo(", "paths": ["src/"], "glob": null, "type": null, "i": false, "fixed": false, "output_mode": "content"}]}],
["grep -rl --include=\"*.py\" foo .", {"searches": [{"tool": "Grep", "pattern": "foo", "paths": ["."], "glob": "*.py", "type": null, "i": false, "fixed": false, "output_mode": "files_with_matches"}]}],
["grep foo src/a.py", {"searches": [{"tool": "Grep", "pattern": "foo", "paths": ["src/a.py"], "glob": null, "type": null, "i": false, "fixed": false, "output_mode": "content"}]}],
["grep -in TODO src/a.py", {"searches": [{"tool": "Grep", "pattern": "TODO", "paths": ["src/a.py"], "glob": null, "type": null, "i": true, "fixed": false, "output_mode": "content"}]}],
["git grep -n foo", {"searches": [{"tool": "Grep", "pattern": "foo", "paths": ["."], "glob": null, "type": null, "i": false, "fixed": false, "output_mode": "content"}]}],
["git grep foo -- src", {"searches": [{"tool": "Grep", "pattern": "foo", "paths": ["src"], "glob": null, "type": null, "i": false, "fixed": false, "output_mode": "content"}]}],
["cat src/a.py | grep foo", {"reads": [{"path": "src/a.py", "range": "whole"}], "searches": []}],
["grep -v foo src/a.py", {"searches": [], "opaque": true}],
["find . -name \"*.py\"", {"searches": [{"tool": "Glob", "pattern": "**/*.py", "paths": ["."], "glob": null, "type": null, "i": false, "fixed": false, "output_mode": "files_with_matches"}]}],
["find src tests -iname \"test_*\"", {"searches": [{"tool": "Glob", "pattern": "**/test_*", "paths": ["src", "tests"], "glob": null, "type": null, "i": false, "fixed": false, "output_mode": "files_with_matches"}]}],
["find . -type f", {"searches": [{"tool": "Glob", "pattern": "**/*", "paths": ["."], "glob": null, "type": null, "i": false, "fixed": false, "output_mode": "files_with_matches"}]}],
["find . -name \"*.pyc\" -delete", {"opaque": true}],
["ls src", {"searches": [{"tool": "Glob", "pattern": "*", "paths": ["src"], "glob": null, "type": null, "i": false, "fixed": false, "output_mode": "files_with_matches"}]}],
["ls -la", {"searches": [{"tool": "Glob", "pattern": "*", "paths": ["."], "glob": null, "type": null, "i": false, "fixed": false, "output_mode": "files_with_matches"}]}],
["echo hi > out.txt", {"writes": [{"path": "out.txt", "kind": "modify"}], "reads": []}],
["printf \"x\" >> log.txt", {"writes": [{"path": "log.txt", "kind": "append"}]}],
["python3 gen.py > gen/out.py 2>&1", {"writes": [{"path": "gen/out.py", "kind": "modify"}], "opaque": true}],
["make 2>/dev/null", {"writes": [], "opaque": false}],
["cat > src/new.py <<'EOF'\ndef f():\n    return 1\nEOF", {"writes": [{"path": "src/new.py", "kind": "modify"}], "reads": [], "opaque": false}],
["cat <<EOF > notes.md\nsome $text\nEOF\ncat notes.md", {"writes": [{"path": "notes.md", "kind": "modify"}], "reads": [{"path": "notes.md", "range": "whole"}]}],
["echo x | tee -a a.log b.log", {"writes": [{"path": "a.log", "kind": "append"}, {"path": "b.log", "kind": "append"}]}],
["touch src/__init__.py", {"writes": [{"path": "src/__init__.py", "kind": "create"}]}],
["rm -f src/old.py", {"writes": [{"path": "src/old.py", "kind": "delete"}]}],
["mv src/a.py src/b.py", {"writes": [{"path": "src/a.py", "kind": "delete"}, {"path": "src/b.py", "kind": "create"}]}],
["cp src/a.py backup/", {"reads": [{"path": "src/a.py", "range": "whole"}], "writes": [{"path": "backup/a.py", "kind": "create"}]}],
["truncate -s 0 log.txt", {"writes": [{"path": "log.txt", "kind": "modify"}]}],
["git checkout -- src/a.py", {"writes": [{"path": "src/a.py", "kind": "modify"}]}],
["git restore src/a.py", {"writes": [{"path": "src/a.py", "kind": "modify"}]}],
["git apply fix.patch", {"opaque": true}],
["git diff HEAD~1 && git status && git log --oneline -3", {"reads": [], "writes": [], "opaque": false}],
["git show HEAD:src/a.py", {"reads": [], "opaque": false}],
["cd src && cat app.py && sed -n \"1,5p\" ../README.md", {"reads": [{"path": "src/app.py", "range": "whole"}, {"path": "README.md", "range": {"lines": [1, 5]}}]}],
["bash -lc 'cd pkg && rg -n foo .'", {"searches": [{"tool": "Grep", "pattern": "foo", "paths": ["pkg"], "glob": null, "type": null, "i": false, "fixed": false, "output_mode": "content"}], "opaque": false}],
["sh -c \"cat a.txt\"", {"reads": [{"path": "a.txt", "range": "whole"}]}],
["env FOO=1 cat a.txt", {"reads": [{"path": "a.txt", "range": "whole"}]}],
["LC_ALL=C grep -r foo src", {"searches": [{"tool": "Grep", "pattern": "foo", "paths": ["src"], "glob": null, "type": null, "i": false, "fixed": false, "output_mode": "content"}]}],
["timeout 10 cat a.txt", {"reads": [{"path": "a.txt", "range": "whole"}]}],
["cat \"my file.txt\"", {"reads": [{"path": "my file.txt", "range": "whole"}]}],
["cat 'it'\\''s.txt'", {"reads": [{"path": "it's.txt", "range": "whole"}]}],
["cat my\\ file.txt", {"reads": [{"path": "my file.txt", "range": "whole"}]}],
["rg \"a\\\"b\" src", {"searches": [{"tool": "Grep", "pattern": "a\"b", "paths": ["src"], "glob": null, "type": null, "i": false, "fixed": false, "output_mode": "content"}]}],
["cat a.txt # trailing comment b.txt", {"reads": [{"path": "a.txt", "range": "whole"}]}],
["cat $(git ls-files)", {"reads": [], "opaque": true}],
["cat `ls`", {"opaque": true}],
["cat src/*.py", {"reads": [], "opaque": true}],
["cat \"$FILE\"", {"reads": [], "opaque": true}],
["python3 script.py", {"opaque": true}],
["python3 -m pytest -q", {"opaque": false}],
["npm test && pytest -q", {"opaque": false}],
["for f in *.py; do cat $f; done", {"opaque": true}],
["(cd src && cat a.py)", {"reads": [{"path": "src/a.py", "range": "whole"}], "opaque": true}],
["xargs cat < files.txt", {"reads": [{"path": "files.txt", "range": "whole"}], "opaque": true}],
["jq .name package.json", {"opaque": true}],
["cat \"unterminated", {"opaque": true}],
["", {"reads": [], "searches": [], "writes": [], "opaque": false}],
["echo > ", {"opaque": true}]
]"##;

/// The test's `strip`: reads without via, searches without via, writes without via.
fn strip(a: &ShellAnalysis) -> Value {
    let v = serde_json::to_value(a).unwrap();
    let drop_via = |k: &str| -> Value {
        Value::Array(
            v[k].as_array()
                .unwrap()
                .iter()
                .map(|x| {
                    let mut o = x.as_object().unwrap().clone();
                    o.remove("via");
                    Value::Object(o)
                })
                .collect(),
        )
    };
    json!({ "reads": drop_via("reads"), "searches": drop_via("searches"), "writes": drop_via("writes"), "opaque": v["opaque"] })
}

#[test]
fn analyze_shell_cases() {
    let cases: Vec<(String, Value)> = serde_json::from_str(CASES).unwrap();
    assert_eq!(cases.len(), 90);
    let mut failures = Vec::new();
    for (cmd, want) in &cases {
        let got = strip(&analyze_shell(Command::Line(cmd)));
        for (k, w) in want.as_object().unwrap() {
            if &got[k] != w {
                failures.push(format!("{k} for {cmd:?}: got {}, want {w}", got[k]));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn argv_form_and_argv_shell_wrappers() {
    assert_eq!(strip(&analyze_shell(Command::Argv(&["cat", "a.txt"])))["reads"], json!([{ "path": "a.txt", "range": "whole" }]));
    assert_eq!(
        strip(&analyze_shell(Command::Argv(&["bash", "-lc", "sed -n '2,4p' x.py"])))["reads"],
        json!([{ "path": "x.py", "range": { "lines": [2, 4] } }])
    );
    // [1, 2] as argv: not strings. The hook's shell_of maps a non-string argv to an opaque analysis.
    let opaque = mascc_stig_lang::extract::shell_of(&json!({ "command": [1, 2] })).unwrap();
    assert!(opaque.opaque);
}

#[test]
fn commands_lists_every_simple_command() {
    assert_eq!(analyze_shell(Command::Line("cd src && cat a | grep b; echo done")).commands, ["cd", "cat", "grep", "echo"]);
}

#[test]
fn never_panics_on_adversarial_input() {
    for s in ["$((((", "\"\"\"", "'", "\\", "<<", "<<EOF", "a >", "| |", "&&&&", ";;;", "$(", "`", "(((", ")))", "cat <<-X\n\tbody\n\tX"] {
        let _ = analyze_shell(Command::Line(s));
    }
    // analyzeShell(undefined): a missing command is no analysis at all for the hook.
    assert!(mascc_stig_lang::extract::shell_of(&json!({})).is_none());
}

#[test]
fn parse_search_output_paths_context_and_single_file() {
    let out = parse_search_output(
        "./src/app.py:1:def foo(a):\n./src/app.py:6:    return foo(1)\nsrc/util.py-2-context\n--\nsrc/util.py:3:print(foo(3))\n--- foo usages ---\n",
        None,
    );
    let got: Vec<(String, Vec<usize>)> = out.into_iter().collect();
    assert_eq!(got, vec![("src/app.py".to_string(), vec![1, 6]), ("src/util.py".to_string(), vec![2, 3])]);
    let single: Vec<(String, Vec<usize>)> = parse_search_output("12:def foo():\n14-    pass\n", Some("src/a.py")).into_iter().collect();
    assert_eq!(single, vec![("src/a.py".to_string(), vec![12, 14])]);
}
