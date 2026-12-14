//! Unit tests of the symbols module.

use std::cell::Cell;
use std::collections::HashMap;

use mascc_stig_lang::*;

const PY: &str = r#"import os

RATE = 3


@cached
def foo(a, b=1):
    """doc"""
    return a * RATE


class Cart:
    def total(self, items) -> int:
        return sum(foo(i) for i in items)

    def empty(self): return 0
"#;

#[test]
fn lang_for_maps_extensions() {
    assert_eq!(lang_for("a/b.py"), Some(Lang::Python));
    assert_eq!(lang_for("x.tsx"), Some(Lang::Tsx));
    assert_eq!(lang_for("x.mts"), Some(Lang::Typescript));
    assert_eq!(lang_for("x.jsx"), Some(Lang::Javascript));
    assert_eq!(lang_for("README.md"), None);
    assert_eq!(lang_for("out/runs.json"), None);
}

#[test]
fn oversized_sources_use_line_fallback() {
    let old = "export function original() { return 1; }\n";
    let big = [
        format!("{old}{}", " ".repeat(MAX_SYMBOL_SOURCE_BYTES)),
        format!("{old}// {}", "界".repeat(MAX_SYMBOL_SOURCE_BYTES.div_ceil(3))),
    ];
    for content in &big {
        assert!(extract_symbols(content, Lang::Typescript).is_empty());
        assert_eq!(parses_cleanly(content, Lang::Typescript), None);
        assert!(referenced_names(content, Lang::Typescript, &[[1, 2]]).is_empty());
        assert!(signature_changes(old, content, Lang::Typescript).is_empty());
    }
    assert_eq!(extract_symbols(old, Lang::Typescript)[0].name, "original", "skipping a large file does not disable healthy parsing");
}

#[test]
fn a_parse_scope_remembers_derived_results() {
    let a = "export const A = { x: 1 };\nexport function f(a: number) { return a; }\n";
    let b = "export const B = 2;\n";
    let reads = Cell::new(0);
    let outside = extract_symbols(a, Lang::Typescript);
    let inside = parse_scope(|| {
        assert!(in_parse_scope());
        for _ in 0..5 {
            assert_eq!(extract_symbols(a, Lang::Typescript), outside, "same symbols as outside a scope");
            assert_eq!(parses_cleanly(a, Lang::Typescript), Some(true));
            let r = memo_parsed(
                "test",
                b,
                Lang::Typescript,
                |_, _| {
                    reads.set(reads.get() + 1);
                    reads.get()
                },
                || 0,
            );
            assert_eq!(*r, 1);
        }
        signature_changes(a, &a.replace("a: number", "a: string"), Lang::Typescript)
    });
    assert_eq!(inside.len(), 1);
    assert!(!in_parse_scope());
    assert_eq!(reads.get(), 1, "a derived result is computed once per text");
    // Scopes nest.
    parse_scope(|| {
        parse_scope(|| {
            extract_symbols(b, Lang::Typescript);
        });
        assert!(in_parse_scope(), "the outer scope stays open");
        extract_symbols(b, Lang::Typescript);
    });
    assert!(!in_parse_scope());
}

#[test]
fn python_functions_decorators_classes_methods_constants() {
    let syms = extract_symbols(PY, Lang::Python);
    let by: HashMap<&str, &CodeSymbol> = syms.iter().map(|s| (s.qualname.as_str(), s)).collect();
    let mut keys: Vec<&str> = by.keys().copied().collect();
    keys.sort();
    assert_eq!(keys, ["Cart", "Cart.empty", "Cart.total", "RATE", "foo"]);
    assert_eq!(
        *by["RATE"],
        CodeSymbol { name: "RATE".into(), qualname: "RATE".into(), kind: SymbolKind::Variable, range: [3, 3], signature: [3, 3], body: None, signature_text: "RATE = 3".into() }
    );
    let foo = by["foo"];
    assert_eq!(foo.kind, SymbolKind::Function);
    assert_eq!(foo.range, [6, 9], "range includes the decorator");
    assert_eq!(foo.signature, [6, 7]);
    assert_eq!(foo.body, Some([8, 9]));
    assert_eq!(foo.signature_text, "@cached def foo(a, b=1)", "decorators are part of the signature");
    assert_eq!(by["Cart.total"].kind, SymbolKind::Method);
    assert_eq!(by["Cart.total"].signature_text, "def total(self, items) -> int");
    // one-line def: signature and body share the line
    assert_eq!((by["Cart.empty"].signature, by["Cart.empty"].body), ([16, 16], Some([16, 16])));
}

#[test]
fn typescript_functions_arrows_classes_interfaces_constants() {
    let src = r#"export function foo(a: number): number {
  return a * 2;
}

export const bar = (y: string): string => y.trim();

const handler = async (req: Req) => {
  return foo(req.n);
};

interface Req { n: number }

export class Cart {
  limit = 10;
  total(items: number[]): number {
    return items.reduce((s, i) => s + foo(i), 0);
  }
}
"#;
    let syms = extract_symbols(src, Lang::Typescript);
    let by: HashMap<&str, &CodeSymbol> = syms.iter().map(|s| (s.qualname.as_str(), s)).collect();
    let mut keys: Vec<&str> = by.keys().copied().collect();
    keys.sort();
    assert_eq!(keys, ["Cart", "Cart.limit", "Cart.total", "Req", "bar", "foo", "handler"]);
    assert_eq!(by["foo"].signature_text, "export function foo(a: number): number");
    assert_eq!((by["foo"].signature, by["foo"].body), ([1, 1], Some([1, 3])));
    assert_eq!(by["bar"].body, None, "expression-bodied arrow: whole declaration is the signature");
    assert_eq!(by["handler"].signature_text, "const handler = async (req: Req) =>");
    assert_eq!(by["Req"].kind, SymbolKind::Type);
    assert_eq!(by["Cart.total"].signature_text, "total(items: number[]): number");
}

#[test]
fn symbols_touching_reports_innermost_symbols_and_facets() {
    let syms = extract_symbols(PY, Lang::Python);
    let t = |r: Range| -> Vec<(String, Vec<Facet>)> { symbols_touching(&syms, r).into_iter().map(|t| (t.symbol.qualname.clone(), t.facets)).collect() };
    assert_eq!(t([7, 7]), vec![("foo".to_string(), vec![Facet::Signature])]);
    assert_eq!(t([9, 9]), vec![("foo".to_string(), vec![Facet::Body])]);
    assert_eq!(t([14, 14]), vec![("Cart.total".to_string(), vec![Facet::Body])]);
    assert!(t([1, 1]).is_empty());
}

#[test]
fn signature_changes_changed_removed_body_only_ignored() {
    let after = PY
        .replace("def foo(a, b=1):", "def foo(a, factor):")
        .replace("return a * RATE", "return a * RATE * 2")
        .replace("RATE = 3", "RATE = 4")
        .replace("def empty(self)", "def clear(self)");
    let ch: Vec<(String, String, Option<String>)> = signature_changes(PY, &after, Lang::Python)
        .into_iter()
        .map(|c| (c.qualname, serde_json::to_value(c.change).unwrap().as_str().unwrap().to_string(), c.after))
        .collect();
    assert_eq!(
        ch,
        vec![
            ("RATE".into(), "changed".into(), Some("RATE = 4".into())),
            ("foo".into(), "changed".into(), Some("@cached def foo(a, factor)".into())),
            ("Cart.empty".into(), "removed".into(), None),
        ]
    );
    let body_only = PY.replace("return a * RATE", "return a * RATE + 0");
    assert!(signature_changes(PY, &body_only, Lang::Python).is_empty());
}

#[test]
fn referenced_names_collects_identifiers_on_the_given_lines() {
    let names = referenced_names(PY, Lang::Python, &[[14, 14]]);
    for n in ["sum", "foo", "i", "items"] {
        assert!(names.contains(n), "{n}");
    }
    assert!(!names.contains("RATE"));
    let ts = referenced_names("const x = api.fetchUser(id);\nconst y = 1;\n", Lang::Typescript, &[[1, 1]]);
    assert!(ts.contains("fetchUser") && ts.contains("api") && !ts.contains("y"));
}

/// A speed check: a busy machine (load 30 to 200 on the shared one) makes it fail without a regression, so it is not in
/// the default run. Run it on a quiet machine: `cargo test --release -p mascc-stig-lang --test unit_symbols -- --ignored`
/// (crates/README.md, "Tests that measure speed"). What the parser extracts is checked by the tests above.
#[test]
#[ignore = "speed: run on a quiet machine with --ignored"]
fn parsing_is_fast_enough_for_checks() {
    let big: String = (0..300).map(|i| format!("def f{i}(a, b):\n    return a + b\n\n")).collect();
    let t0 = std::time::Instant::now();
    for _ in 0..10 {
        extract_symbols(&big, Lang::Python);
    }
    let ms = t0.elapsed().as_secs_f64() * 1000.0 / 10.0;
    // The TypeScript bound is 50 ms; a debug build is allowed more.
    let bound = if cfg!(debug_assertions) { 500.0 } else { 50.0 };
    assert!(ms < bound, "{ms:.1} ms per 900-line file");
}
