//! Git repository discovery without spawning git.

mod common;

use std::fs;
use std::path::PathBuf;

use common::*;
use mascc_stig_git::gitinfo::*;
use mascc_stig_git::git_worktree::list_worktrees;
use mascc_stig_git::hash::blob_oid;

#[test]
fn find_repo_read_head_list_worktrees_agree_with_git() {
    let r = default_repo();
    let main = find_repo(r.main.join("src")).unwrap();
    assert_eq!(main.workspace_root, r.main);
    assert_eq!(main.common_dir, fs::canonicalize(r.main.join(".git")).unwrap());
    assert_eq!(read_head(&main), HeadInfo { branch: Some("main".into()), commit: Some(git(&r.main, &["rev-parse", "HEAD"])) });

    let a = find_repo(r.wt("a")).unwrap();
    assert_eq!(a.workspace_root, r.wt("a"));
    assert_eq!(a.common_dir, main.common_dir, "linked workspace shares the common dir");
    assert_ne!(a.git_dir, main.git_dir);
    assert_eq!(read_head(&a).branch.as_deref(), Some("a"));

    assert_eq!(list_worktrees(&main.common_dir), vec![r.main.clone(), r.wt("a").to_path_buf(), r.wt("b").to_path_buf()]);
    assert_eq!(read_ref(&a, "refs/heads/a"), Some(git(r.wt("a"), &["rev-parse", "HEAD"])));
    assert_eq!(read_ref(&a, "refs/heads/nope"), None);
    assert_eq!(find_repo("/"), None);
}

#[test]
fn read_head_resolves_packed_refs_and_detached_head() {
    let r = make_repo(DEFAULT_FILES, &[]);
    git(&r.main, &["pack-refs", "--all"]);
    let repo = find_repo(&r.main).unwrap();
    let sha = git(&r.main, &["rev-parse", "HEAD"]);
    assert_eq!(read_head(&repo), HeadInfo { branch: Some("main".into()), commit: Some(sha.clone()) });
    git(&r.main, &["checkout", "-q", "--detach"]);
    assert_eq!(read_head(&repo), HeadInfo { branch: None, commit: Some(sha) });
}

#[test]
fn read_head_on_an_unborn_branch() {
    let dir = tempfile::tempdir().unwrap();
    git(dir.path(), &["init", "-q", "-b", "fresh"]);
    let repo = find_repo(dir.path()).unwrap();
    assert_eq!(read_head(&repo), HeadInfo { branch: Some("fresh".into()), commit: None });
}

#[test]
fn read_head_attributes_a_detached_head_during_a_rebase_to_the_branch_being_rebased() {
    let r = make_repo(&[("f.txt", "base\n")], &["a"]);
    let a = r.wt("a");
    // main and a both change f.txt → rebasing a onto main stops on a conflict with HEAD detached
    write(&r.main, "f.txt", "main\n");
    git(&r.main, &["commit", "-qam", "main change"]);
    write(a, "f.txt", "a\n");
    git(a, &["commit", "-qam", "a change"]);
    assert!(git_fails(a, &["rebase", "main"]));
    let repo = find_repo(a).unwrap();
    assert!(!fs::read_to_string(repo.git_dir.join("HEAD")).unwrap().starts_with("ref:"), "HEAD is detached mid-rebase");
    assert_eq!(read_head(&repo).branch.as_deref(), Some("a"));
    git(a, &["rebase", "--abort"]);
    assert_eq!(read_head(&repo).branch.as_deref(), Some("a"));
}

#[test]
fn locate_uses_the_longest_matching_workspace_root() {
    let r = make_repo(DEFAULT_FILES, &[]);
    let nested = r.main.join(".worktrees").join("n");
    git(&r.main, &["worktree", "add", "-q", "-b", "n", nested.to_str().unwrap()]);
    let roots = list_worktrees(r.main.join(".git"));
    assert_eq!(
        locate(nested.join("src").join("app.py"), &roots),
        Some(Located { workspace_root: fs::canonicalize(&nested).unwrap(), rel: "src/app.py".into() })
    );
    assert_eq!(locate(r.main.join("src").join("app.py"), &roots), Some(Located { workspace_root: r.main.clone(), rel: "src/app.py".into() }));
    assert_eq!(locate(r.main.join("new").join("not-yet.txt"), &roots), Some(Located { workspace_root: r.main.clone(), rel: "new/not-yet.txt".into() }));
    assert_eq!(locate("/definitely/elsewhere.txt", &roots), None);
    // A sibling whose name extends the root's is not inside it.
    assert_eq!(locate(PathBuf::from(format!("{}x/f", r.main.display())), &roots), None);
}

#[test]
fn real_path_loose_resolves_symlinks_of_the_existing_part() {
    let dir = tempfile::tempdir().unwrap();
    let real = fs::canonicalize(dir.path()).unwrap();
    fs::create_dir(real.join("d")).unwrap();
    std::os::unix::fs::symlink(real.join("d"), real.join("link")).unwrap();
    assert_eq!(real_path_loose(real.join("link/x/../y/z.txt")), real.join("d/y/z.txt"));
    assert_eq!(normalize(std::path::Path::new("/a/./b/../c")), PathBuf::from("/a/c"));
}

#[test]
fn blob_oid_matches_git_hash_object() {
    let r = make_repo(DEFAULT_FILES, &[]);
    let file = r.main.join("src").join("app.py");
    assert_eq!(blob_oid(&fs::read(&file).unwrap()), git(&r.main, &["hash-object", file.to_str().unwrap()]));
}
