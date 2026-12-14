//! The symbolic analysis against recorded outputs: one repository (a signature change, a changed return and a
//! new caller on the target; a new call and a signature change in the work), and the outputs expected
//! for it (symbolic_expected.json). The fixture is frozen: nothing regenerates it.

use std::path::Path;
use std::process::Command;

use mascc_stig_check::symbolic::{
    annotate_with_symbols, changed_returns, changed_signatures, footprint_of, hunk_symbols, return_contract, reverse_write_skew_findings, write_skew_findings, ReverseOther,
    ReverseSkewInput, SkewChange, SkewReturn, To, WriteSkewInput,
};
use mascc_stig_core::types::{Finding, Other, Severity, TxnRow};
use mascc_stig_git::git::parse_hunks;
use mascc_stig_lang::parse::Lang;
use mascc_stig_lang::references::Resolution;
use serde_json::{json, Value};

fn git(repo: &Path, args: &[&str]) -> String {
    let o = Command::new("git").args(args).current_dir(repo).output().unwrap();
    assert!(o.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&o.stderr));
    String::from_utf8(o.stdout).unwrap().trim().to_string()
}

fn write(repo: &Path, f: &str, t: &str) {
    let p = repo.join(f);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, t).unwrap();
}

fn txn(id: i64, root: &str) -> TxnRow {
    TxnRow {
        id,
        workspace: mascc_stig_git::kinds::local().at("r", mascc_stig_core::this_machine(), root),
        branch: Some("work".into()),
        base_commit: None,
        status: "open".into(),
        began_at: Some(0),
        ended_at: None,
        policy: "branch".into(),
        task_key: None,
        began_rev: None,
        ended_rev: None,
        lease_expires_at: None,
        lease_rev: None,
        host: None,
        host_id: None,
        current_host: None,
    }
}

fn findings_json(fs: &[Finding]) -> Value {
    Value::Array(fs.iter().map(Finding::to_json).collect())
}

#[test]
fn symbolic_matches_the_typescript_build() {
    let expected: Value = serde_json::from_str(include_str!("symbolic_expected.json")).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().canonicalize().unwrap();
    let r = repo.as_path();
    git(r, &["init", "-q", "-b", "main"]);
    git(r, &["config", "user.email", "a@b"]);
    git(r, &["config", "user.name", "a"]);
    write(r, "pkg/__init__.py", "");
    write(r, "pkg/a.py", "def h0(x):\n    return x\n\n\ndef h1(x):\n    return 1\n");
    write(r, "pkg/b.py", "from pkg.a import h0, h1\n\n\ndef use():\n    return 0\n");
    write(r, "pkg/g.py", "def g(x):\n    return x\n");
    git(r, &["add", "-A"]);
    git(r, &["commit", "-qm", "base"]);
    let base = git(r, &["rev-parse", "HEAD"]);
    write(r, "pkg/a.py", "def h0(x, y):\n    return x\n\n\ndef h1(x):\n    return (1, 2)\n");
    write(r, "pkg/c.py", "from pkg.g import g\n\n\ndef k():\n    return g(1)\n");
    git(r, &["add", "-A"]);
    git(r, &["commit", "-qm", "main"]);
    let main = git(r, &["rev-parse", "HEAD"]);
    git(r, &["checkout", "-q", "-b", "work", &base]);
    write(r, "pkg/b.py", "from pkg.a import h0, h1\n\n\ndef use():\n    v = h0(1)\n    w = h1(2) + 8\n    return 0\n");
    write(r, "pkg/g.py", "def g(x, z):\n    return x\n");

    let root = r.to_string_lossy().into_owned();
    let t = txn(7, &root);
    let write_set = vec!["pkg/b.py".to_string(), "pkg/g.py".to_string()];
    let other = Some(Other { commits: Some(vec!["C".into()]), ..Default::default() });
    let to = To::Commit(main.clone());
    let changes: Vec<SkewChange> =
        changed_signatures(&root, &base, ["pkg/a.py"], &to).into_iter().map(|c| SkewChange { change: c, other: other.clone(), live: false, who: "main".into(), seen: false }).collect();
    let returns: Vec<SkewReturn> =
        changed_returns(&root, &base, ["pkg/a.py"], &to).into_iter().map(|c| SkewReturn { change: c, other: other.clone(), live: false, who: "main".into(), seen: false }).collect();
    let ids1 = |_: &str| vec![1];
    let ws = write_skew_findings(&WriteSkewInput { txn: &t, repo_cwd: &root, base: &base, write_set: &write_set, changes, returns, call_ids_for: &ids1 });
    assert_eq!(findings_json(&ws), expected["ws"]);

    let ids2 = |_: &str| vec![2];
    let rev = reverse_write_skew_findings(&ReverseSkewInput {
        txn: &t,
        repo_cwd: &root,
        base: &base,
        write_set: &write_set,
        others: vec![ReverseOther { files: vec!["pkg/a.py".into(), "pkg/c.py".into()], from: base.clone(), to: to.clone(), other: other.clone(), live: false, who: "main".into() }],
        call_ids_for: &ids2,
    });
    assert_eq!(findings_json(&rev), expected["rev"]);

    let mut ww = Finding::new("ww", Severity::Low, 7, "x — likely auto-mergeable, review the combination");
    ww.path = Some("pkg/a.py".into());
    ww.lines = Some((2, 2));
    ww.other_lines = Some((1, 2));
    ww.precision = "lines".into();
    let mut stale = Finding::new("stale_read", Severity::High, 7, "y");
    stale.path = Some("pkg/a.py".into());
    stale.lines = Some((5, 6));
    stale.precision = "lines".into();
    let mut fs1 = vec![ww, stale];
    annotate_with_symbols(&mut fs1, &root, &base);
    assert_eq!(findings_json(&fs1), expected["fs1"]);

    let fp = footprint_of(&root, &base, &To::Workspace(mascc_stig_git::kinds::local().at("r", mascc_stig_core::this_machine(), &root)), &write_set);
    let modified: Vec<&String> = fp.modified.iter().collect();
    assert_eq!(json!(modified), expected["modified"]);
    let before = git(r, &["show", &format!("{base}:pkg/a.py")]);
    let after = git(r, &["show", &format!("{main}:pkg/a.py")]);
    assert_eq!(fp.refs.resolves("pkg/a.py", "h0", &[Some(&before)]), Resolution::Yes);
    assert_eq!(expected["h0"], json!("yes"));
    assert_eq!(fp.refs.resolves("pkg/g.py", "g", &[None]), Resolution::No);
    assert_eq!(expected["g"], json!("no"));

    let hunks = parse_hunks(&git(r, &["diff", "-U0", &base, &main, "--", "pkg/a.py"]));
    let hsy: Vec<Value> = hunks
        .iter()
        .map(|h| match hunk_symbols(h, &before, &after, Lang::Python) {
            None => Value::Null,
            Some(v) => Value::Array(
                v.into_iter()
                    .map(|s| json!({"qualname": s.qualname, "name": s.name, "label": s.label, "baseRange": s.base_range.map(|r| json!([r.0, r.1]))}))
                    .collect(),
            ),
        })
        .collect();
    assert_eq!(Value::Array(hsy), expected["hsy"]);
    assert_eq!(return_contract(Some(&after), "pkg/a.py", "h1").map(Value::from), Some(expected["rc"].clone()));
}
