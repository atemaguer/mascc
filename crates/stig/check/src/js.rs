//! JavaScript semantics the analyses' output depends on: `String.prototype.localeCompare` (ICU root collation) for the
//! orders findings and files are sorted in.

use std::cmp::Ordering;

/// ICU root primary order of ASCII punctuation and symbols (non-ignorable): what `localeCompare` sorts them by.
const PUNCT: &str = "_-,;:!?.'\"()[]{}@*/\\&#%`^+<=>|~$";

/// (primary class, primary weight) of a character: whitespace, punctuation, digits, letters (case-folded), others.
fn primary(c: char) -> (u8, u32) {
    if c.is_whitespace() || c.is_control() {
        return (0, c as u32);
    }
    if let Some(i) = PUNCT.find(c) {
        return (1, i as u32);
    }
    if c.is_ascii_digit() {
        return (2, c as u32);
    }
    if c.is_alphabetic() {
        let l = c.to_lowercase().next().unwrap_or(c);
        return (3, l as u32);
    }
    (4, c as u32)
}

/// `a.localeCompare(b)` as node (ICU, root locale) orders the strings mascc sorts (paths, names, ids): punctuation
/// before digits before letters, letters case-insensitively first, then lower case before upper case.
pub fn locale_compare(a: &str, b: &str) -> Ordering {
    let pa: Vec<(u8, u32)> = a.chars().map(primary).collect();
    let pb: Vec<(u8, u32)> = b.chars().map(primary).collect();
    pa.cmp(&pb)
        .then_with(|| {
            // Tertiary: lower case first.
            for (x, y) in a.chars().zip(b.chars()) {
                let (xu, yu) = (x.is_uppercase(), y.is_uppercase());
                if xu != yu {
                    return if xu { Ordering::Greater } else { Ordering::Less };
                }
            }
            Ordering::Equal
        })
        .then_with(|| a.cmp(b))
}

/// Sort strings by `localeCompare`.
pub fn sort_locale(v: &mut [String]) {
    v.sort_by(|a, b| locale_compare(a, b));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn orders_as_icu() {
        let mut v: Vec<String> = ["b.py", "a_b.py", "a/b.py", "A.py", "a.py", "a-b.py", "a1.py", "B.py"].iter().map(|s| s.to_string()).collect();
        sort_locale(&mut v);
        assert_eq!(v, ["a_b.py", "a-b.py", "a.py", "A.py", "a/b.py", "a1.py", "b.py", "B.py"]);
    }
}
