//! Whose work is never landed automatically: the repository's main checkout, not a linked worktree, and not a clone,
//! whichever machine the clone is on (the coordinator's background runner lands the clones of other machines).

mod common;

use common::*;
use mascc_stig_check::autoland::is_main_checkout;

#[test]
fn the_main_checkout_is_the_main_checkout_and_a_linked_worktree_is_not() {
    let r = default_repo();
    assert!(is_main_checkout(r.main.to_str().unwrap()));
    assert!(!is_main_checkout(r.wt("a").to_str().unwrap()));
}

#[test]
fn a_clone_of_another_machine_is_not_the_main_checkout() {
    let r = make_repo(DEFAULT_FILES, &[]);
    let clone = r.base().join("clone");
    git(r.base(), &["clone", "-q", r.main.to_str().unwrap(), clone.to_str().unwrap()]);
    assert!(is_main_checkout(clone.to_str().unwrap()), "a plain clone is a repository of its own");
    // What `mascc workspace join` writes in a clone it joins to a coordinator on another machine.
    for (k, v) in [("mascc.workspace", "ws-elsewhere"), ("mascc.repository", "repo"), ("mascc.server", "127.0.0.1:1"), ("mascc.machine", "another-machine")] {
        git(&clone, &["config", k, v]);
    }
    assert!(!is_main_checkout(clone.to_str().unwrap()));
}
