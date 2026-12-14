//! Parity with the recorded outputs, per file: symbols, clean parses, referenced names, symbols touched, the reference
//! index and contracts (frozen fixtures, tests/common).

mod common;

use common::{corpus, fixture, u16_at, Check};
use mascc_stig_lang::*;
use serde_json::{json, Value};

#[test]
fn per_file_parity() {
    let c = corpus();
    let want = fixture("files");
    let want = want.as_array().unwrap();
    let mut check = Check::new("per-file");
    for (f, w) in c.files.iter().zip(want) {
        let lang = lang_for(&f.path).unwrap();
        let p = &f.path;
        let symbols = extract_symbols(&f.content, lang);
        check.eq(|| format!("{p}: symbols"), &serde_json::to_value(&symbols).unwrap(), &sans_comments(&w["symbols"]));
        check.eq(|| format!("{p}: clean"), &json!(parses_cleanly(&f.content, lang)), &w["clean"]);
        for r in w["referenced"].as_array().unwrap() {
            let ranges: Vec<Range> = serde_json::from_value(r["ranges"].clone()).unwrap();
            let got: Vec<String> = referenced_names(&f.content, lang, &ranges).into_iter().collect();
            check.eq(|| format!("{p}: referenced {ranges:?}"), &json!(got), &r["names"]);
        }
        for t in w["touching"].as_array().unwrap() {
            let range: Range = serde_json::from_value(t["range"].clone()).unwrap();
            let got: Vec<Value> = symbols_touching(&symbols, range)
                .iter()
                .map(|t| json!({ "qualname": t.symbol.qualname, "facets": t.facets }))
                .collect();
            check.eq(|| format!("{p}: touching {range:?}"), &json!(got), &t["hits"]);
        }
        let idx = interface_references(&f.content, lang);
        let wr = &w["references"];
        let all: Vec<Value> = idx.all.iter().map(|r| json!([r.line, r.name, r.source, u16_at(&f.content, r.index), r.free])).collect();
        check.eq(|| format!("{p}: references.all"), &json!(all), &wr["all"]);
        check.eq(|| format!("{p}: references.exports"), &serde_json::to_value(&idx.exports).unwrap(), &wr["exports"]);
        check.eq(|| format!("{p}: references.stars"), &json!(idx.stars), &wr["stars"]);
        check.eq(|| format!("{p}: references.reexports"), &serde_json::to_value(&idx.reexports).unwrap(), &wr["reexports"]);
        check.eq(|| format!("{p}: references.imports"), &serde_json::to_value(&idx.imports).unwrap(), &wr["imports"]);
        let lines: Vec<Value> = idx
            .lines
            .iter()
            .map(|(l, rs)| json!([l, rs.iter().map(|r| json!([r.name, r.source, u16_at(&f.content, r.index)])).collect::<Vec<_>>()]))
            .collect();
        check.eq(|| format!("{p}: references.lines"), &json!(lines), &wr["lines"]);
        if let Some(got) = contracts_json(&f.content, lang) {
            check.eq(|| format!("{p}: contracts"), &got, &sans_comments(&w["contracts"]));
        }
    }
    check.finish();
}

/// The fixture without the block comments of its headers (a function's, a method's or a class's `signatureText`, a
/// contract's `sig`). Headers have dropped comments since 2026-12-03: whitespace-normalized, a comment in a multi-line
/// signature (`channels=(),  # noqa: A002`, `// see: x`) swallowed the parameters after it. Of the fixture's headers,
/// only block comments survived normalization intact.
fn sans_comments(v: &Value) -> Value {
    match v {
        Value::Array(xs) => Value::Array(xs.iter().map(sans_comments).collect()),
        Value::Object(m) => {
            let header = m.get("kind").and_then(Value::as_str).is_some_and(|k| matches!(k, "function" | "method" | "class"));
            Value::Object(
                m.iter()
                    .map(|(k, x)| (k.clone(), if header && (k == "signatureText" || k == "sig") { strip_block_comments(x) } else { sans_comments(x) }))
                    .collect(),
            )
        }
        x => x.clone(),
    }
}

fn strip_block_comments(v: &Value) -> Value {
    match v {
        Value::String(t) if t.contains("/*") => {
            let mut out = String::new();
            let mut rest = t.as_str();
            while let Some(a) = rest.find("/*") {
                let Some(b) = rest[a + 2..].find("*/") else { break };
                out.push_str(&rest[..a]);
                out.push(' ');
                rest = &rest[a + 2 + b + 2..];
            }
            out.push_str(rest);
            Value::String(out.split(' ').filter(|w| !w.is_empty()).collect::<Vec<_>>().join(" "))
        }
        x => x.clone(),
    }
}

fn contracts_json(content: &str, lang: Lang) -> Option<Value> {
    let c = mascc_stig_lang::livesymbols::contracts(content, lang)?;
    Some(serde_json::to_value(c).unwrap())
}
