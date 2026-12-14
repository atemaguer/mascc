//! JSON as JavaScript's `JSON.stringify` writes it. serde_json (with `preserve_order`) keeps object keys in insertion
//! order, as JavaScript objects do; this module formats numbers the way JavaScript does (`1`, not `1.0`; `1e+21`) and
//! indents like `JSON.stringify(v, null, 2)`. mascc's `--json` output is contract, so every printer uses this.

use serde_json::Value;

/// A number as JavaScript's `String(n)` / `JSON.stringify(n)` writes it (non-finite numbers are `null` in JSON).
pub fn js_number(n: f64) -> String {
    if !n.is_finite() {
        return "null".into();
    }
    if n == 0.0 {
        return "0".into();
    }
    if n.fract() == 0.0 && n.abs() < 1e21 {
        return format!("{}", n as i128);
    }
    // Shortest round-trip digits, then JavaScript's placement rules (Number::toString, ECMA-262 6.1.6.1.20).
    let e = format!("{:e}", n.abs());
    let (mant, exp) = e.split_once('e').unwrap_or((&e, "0"));
    let exp: i32 = exp.parse().unwrap_or(0);
    let digits: String = mant.chars().filter(|c| *c != '.').collect();
    let k = digits.len() as i32;
    let nexp = exp + 1; // the position of the decimal point relative to the digits
    let sign = if n < 0.0 { "-" } else { "" };
    let body = if k <= nexp && nexp <= 21 {
        format!("{}{}", digits, "0".repeat((nexp - k) as usize))
    } else if 0 < nexp && nexp <= 21 {
        format!("{}.{}", &digits[..nexp as usize], &digits[nexp as usize..])
    } else if -6 < nexp && nexp <= 0 {
        format!("0.{}{}", "0".repeat((-nexp) as usize), digits)
    } else {
        let e = nexp - 1;
        let es = if e >= 0 { format!("+{e}") } else { format!("{e}") };
        if k == 1 {
            format!("{digits}e{es}")
        } else {
            format!("{}.{}e{}", &digits[..1], &digits[1..], es)
        }
    };
    format!("{sign}{body}")
}

fn number(n: &serde_json::Number) -> String {
    if let Some(i) = n.as_i64() {
        return i.to_string();
    }
    if let Some(u) = n.as_u64() {
        return u.to_string();
    }
    js_number(n.as_f64().unwrap_or(f64::NAN))
}

/// A string as `JSON.stringify` quotes it.
pub fn quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn write(v: &Value, indent: &str, cur: &str, out: &mut String) {
    match v {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => out.push_str(&number(n)),
        Value::String(s) => out.push_str(&quote(s)),
        Value::Array(a) => {
            if a.is_empty() {
                out.push_str("[]");
                return;
            }
            let inner = format!("{cur}{indent}");
            out.push('[');
            for (i, x) in a.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                if !indent.is_empty() {
                    out.push('\n');
                    out.push_str(&inner);
                }
                write(x, indent, &inner, out);
            }
            if !indent.is_empty() {
                out.push('\n');
                out.push_str(cur);
            }
            out.push(']');
        }
        Value::Object(o) => {
            if o.is_empty() {
                out.push_str("{}");
                return;
            }
            let inner = format!("{cur}{indent}");
            out.push('{');
            for (i, (k, x)) in o.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                if !indent.is_empty() {
                    out.push('\n');
                    out.push_str(&inner);
                }
                out.push_str(&quote(k));
                out.push(':');
                if !indent.is_empty() {
                    out.push(' ');
                }
                write(x, indent, &inner, out);
            }
            if !indent.is_empty() {
                out.push('\n');
                out.push_str(cur);
            }
            out.push('}');
        }
    }
}

/// `JSON.stringify(v)`.
pub fn stringify(v: &Value) -> String {
    let mut out = String::new();
    write(v, "", "", &mut out);
    out
}

/// JSON with sorted object keys (src/hash.ts stableJson), so equal values serialise identically: keys sorted by UTF-16
/// code units as JavaScript compares strings, except that, as in every JavaScript object, array-index keys ("0", "17")
/// come first, in numeric order.
pub fn stable_json(v: &Value) -> String {
    fn index(k: &str) -> Option<u32> {
        let n: u32 = k.parse().ok()?;
        (n != u32::MAX && n.to_string() == k).then_some(n)
    }
    fn go(v: &Value, out: &mut String) {
        match v {
            Value::Array(a) => {
                out.push('[');
                for (i, x) in a.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    go(x, out);
                }
                out.push(']');
            }
            Value::Object(m) => {
                let mut keys: Vec<&String> = m.keys().collect();
                keys.sort_by(|a, b| match (index(a), index(b)) {
                    (Some(x), Some(y)) => x.cmp(&y),
                    (Some(_), None) => std::cmp::Ordering::Less,
                    (None, Some(_)) => std::cmp::Ordering::Greater,
                    (None, None) => a.encode_utf16().cmp(b.encode_utf16()),
                });
                out.push('{');
                for (i, k) in keys.into_iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    out.push_str(&quote(k));
                    out.push(':');
                    go(&m[k], out);
                }
                out.push('}');
            }
            other => write(other, "", "", out),
        }
    }
    let mut out = String::new();
    go(v, &mut out);
    out
}

/// `JSON.stringify(v, null, 2)`.
pub fn pretty(v: &Value) -> String {
    let mut out = String::new();
    write(v, "  ", "", &mut out);
    out
}

/// A float as a JSON value; integral values become integers (as JavaScript has one number type).
pub fn num(n: f64) -> Value {
    if n.fract() == 0.0 && n.abs() < 9.007_199_254_740_992e15 {
        Value::from(n as i64)
    } else {
        serde_json::Number::from_f64(n).map(Value::Number).unwrap_or(Value::Null)
    }
}

/// Parse JSON as `JSON.parse` would (objects keep their key order; a repeated key keeps its first position, last value).
pub fn parse(text: &str) -> Result<Value, String> {
    // JSON.parse accepts a leading BOM? No: it fails on it. Whitespace around the value is allowed.
    serde_json::from_str(text).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    #[test]
    fn stable_json_as_hash_ts_writes_it() {
        let v = serde_json::json!({ "b": 1, "a": { "z": null, "y": [2.0, "x\n"] }, "10": 0, "2": 0, "A": true, "01": 0 });
        assert_eq!(super::stable_json(&v), r#"{"2":0,"10":0,"01":0,"A":true,"a":{"y":[2,"x\n"],"z":null},"b":1}"#);
    }

    use super::*;
    use serde_json::json;

    #[test]
    fn numbers_like_javascript() {
        assert_eq!(js_number(1.0), "1");
        assert_eq!(js_number(0.5), "0.5");
        assert_eq!(js_number(-2.25), "-2.25");
        assert_eq!(js_number(1e21), "1e+21");
        assert_eq!(js_number(1.5e-7), "1.5e-7");
        assert_eq!(js_number(0.000001), "0.000001");
        assert_eq!(js_number(123456789.125), "123456789.125");
        assert_eq!(js_number(1.0 / 3.0), "0.3333333333333333");
        assert_eq!(js_number(f64::NAN), "null");
    }

    #[test]
    fn pretty_like_json_stringify() {
        let v = json!({"a": 1, "b": [], "c": {}, "d": [1, {"e": null}], "f": "x\"\n\u{1}"});
        assert_eq!(pretty(&v), "{\n  \"a\": 1,\n  \"b\": [],\n  \"c\": {},\n  \"d\": [\n    1,\n    {\n      \"e\": null\n    }\n  ],\n  \"f\": \"x\\\"\\n\\u0001\"\n}");
        assert_eq!(stringify(&v), "{\"a\":1,\"b\":[],\"c\":{},\"d\":[1,{\"e\":null}],\"f\":\"x\\\"\\n\\u0001\"}");
        assert_eq!(stringify(&json!(2.0)), "2");
    }

    #[test]
    fn key_order_kept() {
        let v = parse(r#"{"z":1,"a":2,"z":3}"#).unwrap();
        assert_eq!(stringify(&v), r#"{"z":3,"a":2}"#);
    }
}
