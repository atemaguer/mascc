//! Files a change moved (`git mv`, often with small edits), as git's rename detection finds them: a file the change
//! deleted and one it added whose lines are mostly the same (at least half, git's default similarity), of the same
//! kind. The analyses that judge what a change removed follow a move instead of reading it as every name of the file
//! deleted ("main has calls of X that your change breaks" for calls inside the moved file itself).

use std::collections::{HashMap, HashSet};

use mascc_stig_core::workspace::Hunk;
use mascc_stig_git::udiff::{hunks, HunkOptions};

/// git's default rename similarity: half of the lines.
const SIMILARITY: f64 = 0.5;
/// Pairs compared at most (deleted × added): past it, no move is found (a branch that deletes 900 files and adds a few).
const MAX_PAIRS: usize = 20_000;

fn ext(p: &str) -> &str {
    let base = p.rsplit('/').next().unwrap_or(p);
    base.rsplit_once('.').map(|(_, e)| e).unwrap_or("")
}

fn lines(t: &str) -> HashSet<&str> {
    t.split('\n').map(str::trim).filter(|l| !l.is_empty()).collect()
}

/// The moves among `deleted` (path, its text before) and `added` (path, its text after): old path → new path, each
/// file in at most one move, the most similar first.
pub fn moved_files(deleted: &[(String, String)], added: &[(String, String)]) -> HashMap<String, String> {
    let mut out = HashMap::new();
    if deleted.is_empty() || added.is_empty() || deleted.len().saturating_mul(added.len()) > MAX_PAIRS {
        return out;
    }
    let added_lines: Vec<HashSet<&str>> = added.iter().map(|(_, t)| lines(t)).collect();
    let mut scored: Vec<(f64, usize, usize)> = vec![];
    for (i, (dp, dt)) in deleted.iter().enumerate() {
        let dl = lines(dt);
        if dl.is_empty() {
            continue;
        }
        for (j, (ap, _)) in added.iter().enumerate() {
            if ext(dp) != ext(ap) || added_lines[j].is_empty() {
                continue;
            }
            let common = dl.intersection(&added_lines[j]).count() as f64;
            let score = common / dl.len().max(added_lines[j].len()) as f64;
            if score >= SIMILARITY {
                scored.push((score, i, j));
            }
        }
    }
    scored.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)).then(a.2.cmp(&b.2)));
    let (mut used_d, mut used_a) = (HashSet::new(), HashSet::new());
    for (_, i, j) in scored {
        if !used_d.contains(&i) && !used_a.contains(&j) {
            used_d.insert(i);
            used_a.insert(j);
            out.insert(deleted[i].0.clone(), added[j].0.clone());
        }
    }
    out
}

/// The hunks of the change from text `a` to text `b` (no context), as `git diff -U0` gives them.
pub fn text_hunks(a: &str, b: &str) -> Vec<Hunk> {
    hunks(a, b, &HunkOptions { context: Some(0), ..Default::default() })
        .into_iter()
        .map(|h| {
            let side = |start: i64, n: i64| if n == 0 { (start + 1, start) } else { (start, start + n - 1) };
            Hunk { old: side(h.old_start, h.old_lines), new: side(h.new_start, h.new_lines) }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_moved_file_with_a_small_edit_is_found_and_unrelated_files_are_not() {
        let lib = "def helper(a, b):\n    return a + b\n\n\ndef total(xs):\n    return sum(xs)\n";
        let deleted = vec![("pkg/old.py".to_string(), lib.to_string()), ("pkg/gone.py".to_string(), "X = 1\n".to_string())];
        let added = vec![("pkg/core/lib.py".to_string(), format!("# moved\n{lib}")), ("pkg/new.py".to_string(), "Y = 2\n".to_string()), ("pkg/core/lib.ts".to_string(), lib.to_string())];
        let m = moved_files(&deleted, &added);
        assert_eq!(m.len(), 1);
        assert_eq!(m["pkg/old.py"], "pkg/core/lib.py");
    }

    #[test]
    fn hunks_of_two_texts_are_those_of_git_diff_u0() {
        assert_eq!(text_hunks("a\nb\nc\n", "a\nB\nc\nd\n"), vec![Hunk { old: (2, 2), new: (2, 2) }, Hunk { old: (4, 3), new: (4, 4) }]);
        assert_eq!(text_hunks("a\nb\n", "b\n"), vec![Hunk { old: (1, 1), new: (1, 0) }]);
    }
}
