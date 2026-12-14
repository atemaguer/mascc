//! `merge_concurrent_additions`: the merge of concurrent additions of distinct new definitions.

use mascc_stig_check::wwsymbols::{concurrent_additions, merge_concurrent_additions};
use mascc_stig_git::git::Hunk;

fn ins(p: i64, n0: i64, n1: i64) -> Hunk {
    Hunk { old: (p, p - 1), new: (n0, n1) }
}

#[test]
fn applies_a_disjoint_edit_and_a_shared_anchor_pair_of_additions() {
    let base = "def a():\n    return 1\n\n\ndef b():\n    return 2\n";
    let ours = "def a():\n    return 10\n\n\ndef b():\n    return 2\n\n\ndef c():\n    return 3\n";
    let theirs = "def a():\n    return 1\n\n\ndef b():\n    return 2\n\n\ndef d():\n    return 4\n";
    let merged = merge_concurrent_additions("m.py", base, ours, theirs, &[Hunk { old: (2, 2), new: (2, 2) }, ins(7, 7, 10)], &[ins(7, 7, 10)]);
    assert_eq!(merged.as_deref(), Some("def a():\n    return 10\n\n\ndef b():\n    return 2\n\n\ndef c():\n    return 3\n\n\ndef d():\n    return 4\n"));
    let adds = concurrent_additions("m.py", &[ins(7, 7, 10)], &[ins(7, 7, 10)], base, ours, theirs).unwrap();
    assert_eq!(adds.mine, vec!["c".to_string()]);
    assert_eq!(adds.theirs, vec!["d".to_string()]);
}

#[test]
fn refuses_edits_that_are_not_apart_and_files_without_a_parser() {
    let base = "def a():\n    return 1\n";
    let ours = "def a():\n    return 1\n\n\ndef c():\n    return 3\n";
    let theirs = "def a():\n    return 5\n";
    assert_eq!(merge_concurrent_additions("m.py", base, ours, theirs, &[ins(3, 3, 5)], &[Hunk { old: (2, 2), new: (2, 2) }]), None);
    assert_eq!(merge_concurrent_additions("notes.txt", base, ours, ours, &[ins(3, 3, 5)], &[ins(3, 3, 5)]), None);
}

#[test]
fn the_same_name_added_on_both_sides_is_no_concurrent_addition() {
    let base = "def a():\n    return 1\n";
    let ours = "def a():\n    return 1\n\n\ndef c():\n    return 3\n";
    let theirs = "def a():\n    return 1\n\n\ndef c():\n    return 4\n";
    assert_eq!(concurrent_additions("m.py", &[ins(3, 3, 5)], &[ins(3, 3, 5)], base, ours, theirs), None);
}
