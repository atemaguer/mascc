//! JavaScript string semantics, which mascc's outputs follow exactly: `\s` and `trim()`
//! whitespace, `\w` (ASCII), `\b` word boundaries, UTF-16 lengths and ordering, `path.posix`.

use std::cmp::Ordering;

/// JavaScript's `\s` (WhiteSpace and LineTerminator): also what `String.prototype.trim` removes.
pub fn is_space(c: char) -> bool {
    matches!(
        c,
        '\t' | '\n' | '\u{0B}' | '\u{0C}' | '\r' | ' ' | '\u{A0}' | '\u{1680}' | '\u{2000}'..='\u{200A}'
            | '\u{2028}' | '\u{2029}' | '\u{202F}' | '\u{205F}' | '\u{3000}' | '\u{FEFF}'
    )
}

/// JavaScript's `\w`: ASCII letters, digits and `_`.
pub fn is_word(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

/// An identifier character in the TypeScript build's patterns (`[\w$]`).
pub fn is_ident(c: char) -> bool {
    is_word(c) || c == '$'
}

/// `s.trim()`.
pub fn trim(s: &str) -> &str {
    s.trim_matches(is_space)
}

/// `s.replace(/\s+/g, ' ').trim()`.
pub fn norm(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut space = false;
    for c in trim(s).chars() {
        if is_space(c) {
            space = true;
        } else {
            if space {
                out.push(' ');
                space = false;
            }
            out.push(c);
        }
    }
    out
}

/// `s.length`: UTF-16 code units.
pub fn utf16_len(s: &str) -> usize {
    s.chars().map(char::len_utf16).sum()
}

/// String comparison as JavaScript does it (`<`, the default `sort`): by UTF-16 code units.
pub fn utf16_cmp(a: &str, b: &str) -> Ordering {
    a.encode_utf16().cmp(b.encode_utf16())
}

/// The byte offset in `s` of UTF-16 offset `units` (clamped to the end; inside a surrogate pair: after it).
pub fn byte_at_utf16(s: &str, units: usize) -> usize {
    let mut n = 0;
    for (i, c) in s.char_indices() {
        if n >= units {
            return i;
        }
        n += c.len_utf16();
    }
    s.len()
}

/// `s.slice(0, units)` (UTF-16 units; a split surrogate pair is dropped).
pub fn slice_utf16_prefix(s: &str, units: usize) -> &str {
    let mut n = 0;
    for (i, c) in s.char_indices() {
        if n + c.len_utf16() > units {
            return &s[..i];
        }
        n += c.len_utf16();
    }
    s
}

/// UTF-16 offset of byte offset `byte` in `s`.
pub fn utf16_at_byte(s: &str, byte: usize) -> usize {
    utf16_len(&s[..byte])
}

/// Is there a `\b` boundary (JavaScript, ASCII `\w`) at byte offset `i` of `s`?
pub fn word_boundary(s: &str, i: usize) -> bool {
    let before = s[..i].chars().next_back().is_some_and(is_word);
    let after = s[i..].chars().next().is_some_and(is_word);
    before != after
}

/// The first match of `\bneedle\b` in `s` at or after byte `from` (JavaScript `\b`).
pub fn find_word(s: &str, needle: &str, from: usize) -> Option<usize> {
    if needle.is_empty() {
        return (from..=s.len()).find(|&i| s.is_char_boundary(i) && word_boundary(s, i));
    }
    let mut at = from;
    while let Some(k) = s[at..].find(needle) {
        let i = at + k;
        if word_boundary(s, i) && word_boundary(s, i + needle.len()) {
            return Some(i);
        }
        at = i + s[i..].chars().next().map_or(1, char::len_utf8);
    }
    None
}

/// `/\bneedle\b/.test(s)`.
pub fn has_word(s: &str, needle: &str) -> bool {
    find_word(s, needle, 0).is_some()
}

/// `/(?:^|[^\w$])needle(?![\w$])/.test(s)`: `needle` as a whole identifier.
pub fn has_ident(s: &str, needle: &str) -> bool {
    let mut at = 0;
    while let Some(k) = s[at..].find(needle) {
        let i = at + k;
        let before = s[..i].chars().next_back();
        let after = s[i + needle.len()..].chars().next();
        if !before.is_some_and(is_ident) && !after.is_some_and(is_ident) {
            return true;
        }
        at = i + s[i..].chars().next().map_or(1, char::len_utf8);
        if needle.is_empty() && at > s.len() {
            break;
        }
    }
    false
}

/// `str.replace(/[.*+?^${}()|[\]\\]/g, '\\$&')`.
pub fn escape_regex(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if ".*+?^${}()|[]\\".contains(c) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// Node's `path.posix` helpers used by the TypeScript build.
pub mod posix {
    /// `path.posix.normalize`.
    pub fn normalize(p: &str) -> String {
        if p.is_empty() {
            return ".".into();
        }
        let absolute = p.starts_with('/');
        let trailing = p.ends_with('/');
        let mut parts: Vec<&str> = Vec::new();
        for seg in p.split('/') {
            match seg {
                "" | "." => {}
                ".." => {
                    if parts.last().is_some_and(|l| *l != "..") {
                        parts.pop();
                    } else if !absolute {
                        parts.push("..");
                    }
                }
                s => parts.push(s),
            }
        }
        let mut out = parts.join("/");
        if out.is_empty() && !absolute {
            out = ".".into();
        }
        if !out.is_empty() && trailing {
            out.push('/');
        }
        if absolute {
            format!("/{out}")
        } else {
            out
        }
    }

    /// `path.posix.join`.
    pub fn join(parts: &[&str]) -> String {
        let joined: Vec<&str> = parts.iter().copied().filter(|s| !s.is_empty()).collect();
        if joined.is_empty() {
            return ".".into();
        }
        normalize(&joined.join("/"))
    }

    /// `path.posix.dirname`.
    pub fn dirname(p: &str) -> String {
        if p.is_empty() {
            return ".".into();
        }
        let absolute = p.starts_with('/');
        let trimmed = p.trim_end_matches('/');
        if trimmed.is_empty() {
            return "/".into();
        }
        match trimmed.rfind('/') {
            None => ".".into(),
            Some(i) => {
                let d = trimmed[..i].trim_end_matches('/');
                if d.is_empty() {
                    if absolute {
                        "/".into()
                    } else {
                        // "//a" style without a leading slash can't happen here.
                        ".".into()
                    }
                } else {
                    d.into()
                }
            }
        }
    }

    /// `path.posix.basename`.
    pub fn basename(p: &str) -> String {
        let trimmed = p.trim_end_matches('/');
        if trimmed.is_empty() {
            return String::new();
        }
        match trimmed.rfind('/') {
            None => trimmed.into(),
            Some(i) => trimmed[i + 1..].into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn norm_and_words() {
        assert_eq!(norm("  def  f(x)\n\t:\u{FEFF}"), "def f(x) :");
        assert!(has_word("a foo_b foo", "foo"));
        assert!(!has_word("foo_b", "foo"));
        assert_eq!(find_word("x $a $a", "$a", 0), None, "\\b before $ needs a word character before it");
        assert_eq!(find_word("x$a", "$a", 0), Some(1));
        assert!(has_ident("(h1)", "h1"));
        assert!(!has_ident("$h1 h1x", "h1"));
    }

    #[test]
    fn posix_paths() {
        assert_eq!(posix::normalize("a/./b/../c/"), "a/c/");
        assert_eq!(posix::normalize("../a/../../b"), "../../b");
        assert_eq!(posix::normalize("/../a"), "/a");
        assert_eq!(posix::join(&["src", "./x.js"]), "src/x.js");
        assert_eq!(posix::join(&["src", "", "x"]), "src/x");
        assert_eq!(posix::dirname("x.py"), ".");
        assert_eq!(posix::dirname("/a"), "/");
        assert_eq!(posix::dirname("a/b/"), "a");
        assert_eq!(posix::basename("a/b.py"), "b.py");
        assert_eq!(posix::basename("a/b/"), "b");
    }

    #[test]
    fn utf16() {
        assert_eq!(utf16_len("a😀"), 3);
        assert_eq!(slice_utf16_prefix("a😀b", 2), "a");
        assert_eq!(utf16_cmp("\u{FFFF}", "😀"), Ordering::Greater);
    }
}

/// `s.split(from).join(to)` (an empty `from` splits between characters).
pub fn split_join(s: &str, from: &str, to: &str) -> String {
    if from.is_empty() {
        let mut out = String::with_capacity(s.len());
        for (i, c) in s.chars().enumerate() {
            if i > 0 {
                out.push_str(to);
            }
            out.push(c);
        }
        return out;
    }
    s.replace(from, to)
}

/// A number as JavaScript prints it (`String(n)`, `JSON.stringify(n)`).
pub fn number(n: &serde_json::Number) -> String {
    if let Some(i) = n.as_i64() {
        return i.to_string();
    }
    if let Some(u) = n.as_u64() {
        return u.to_string();
    }
    f64_to_js(n.as_f64().unwrap_or(f64::NAN))
}

/// `Number.prototype.toString()` for a finite f64.
pub fn f64_to_js(f: f64) -> String {
    if f.is_nan() {
        return "NaN".into();
    }
    if f.is_infinite() {
        return if f > 0.0 { "Infinity".into() } else { "-Infinity".into() };
    }
    if f == 0.0 {
        return "0".into();
    }
    let neg = f < 0.0;
    // Shortest round-trip digits and the decimal exponent.
    let e = format!("{:e}", f.abs());
    let (mant, exp) = e.split_once('e').unwrap();
    let digits: String = mant.chars().filter(|c| *c != '.').collect();
    let k = digits.len() as i32;
    let n = exp.parse::<i32>().unwrap() + 1;
    let body = if k <= n && n <= 21 {
        format!("{digits}{}", "0".repeat((n - k) as usize))
    } else if 0 < n && n <= 21 {
        format!("{}.{}", &digits[..n as usize], &digits[n as usize..])
    } else if -6 < n && n <= 0 {
        format!("0.{}{digits}", "0".repeat((-n) as usize))
    } else {
        let sign = if n > 0 { "+" } else { "-" };
        if k == 1 {
            format!("{digits}e{sign}{}", (n - 1).abs())
        } else {
            format!("{}.{}e{sign}{}", &digits[..1], &digits[1..], (n - 1).abs())
        }
    };
    if neg {
        format!("-{body}")
    } else {
        body
    }
}

/// `JSON.stringify(value)` with sorted object keys (src/hash.ts stableJson): mascc-stig-core's.
pub use mascc_stig_core::json::stable_json;

/// `String(v)` for a JSON value.
pub fn to_js_string(v: &serde_json::Value) -> String {
    use serde_json::Value;
    match v {
        Value::Null => "null".into(),
        Value::String(s) => s.clone(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => number(n),
        Value::Array(a) => a.iter().map(|x| if x.is_null() { String::new() } else { to_js_string(x) }).collect::<Vec<_>>().join(","),
        Value::Object(_) => "[object Object]".into(),
    }
}

#[cfg(test)]
mod number_tests {
    use super::*;

    #[test]
    fn js_numbers() {
        for (f, s) in [(1.0, "1"), (0.1, "0.1"), (1e21, "1e+21"), (1e-7, "1e-7"), (123.456, "123.456"), (1.5e-6, "0.0000015"), (-2.5, "-2.5"), (1e20, "100000000000000000000"), (1.25e22, "1.25e+22")] {
            assert_eq!(f64_to_js(f), s);
        }
        assert_eq!(stable_json(&serde_json::json!({"b": 1, "a": [null, "x\n"], "A": true})), r#"{"A":true,"a":[null,"x\n"],"b":1}"#);
    }
}
