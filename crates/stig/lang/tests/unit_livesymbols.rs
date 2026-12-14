//! Symbol-level changes and relevance, without the hook.

use std::collections::HashSet;

use mascc_stig_lang::livesymbols::{judge, symbol_diff, Footprint, Reason, SymbolChange, Where};
use mascc_stig_lang::references::{AddOpts, Lines, NameRefs};
use mascc_stig_lang::Lang;

fn texts(cs: Option<Vec<SymbolChange>>) -> Vec<String> {
    cs.unwrap_or_default().iter().map(|c| format!("{}{}", c.text, if c.contract { " [contract]" } else { "" })).collect()
}

const H0: &str = "# helper h0\n\n\ndef h0(x):\n    return x + 3\n";

fn py(before: &str, after: &str) -> Vec<String> {
    texts(symbol_diff(before, after, Lang::Python))
}

#[test]
fn caller_advice_is_conservative() {
    let diff = |after: &str| symbol_diff(H0, after, Lang::Python).unwrap().remove(0).advice;
    let pair = "h0 now returns a pair (tuple) instead of a number; callers that used its value need `[0]` or to unpack it.";
    assert_eq!(diff(&H0.replace("return x + 3", "return (x + 3, x)")).as_deref(), Some(pair));
    assert_eq!(diff(&H0.replace("return x + 3", "value = x + 3\n    return (value, x)")).as_deref(), Some(pair));
    assert_eq!(diff(&H0.replace("return x + 3", "return other(x, 3)")), None, "commas in a call do not imply a tuple");
    assert_eq!(diff(&H0.replace("return x + 3", "if x:\n        return (x, x)\n    return 0")), None, "mixed return shapes stay unknown");
    assert_eq!(diff(&H0.replace("h0(x)", "h0(x, scale)")).as_deref(), Some("Callers must pass scale."));
    assert_eq!(diff(&H0.replace("h0(x)", "h0(x, scale=1)")), None, "a default is optional");
    let js = symbol_diff("function h(x) { return x; }", "function h(x, scale = 1) { return x; }", Lang::Javascript).unwrap();
    assert_eq!(js[0].advice, None);
}

#[test]
fn python_disruptor_changes_are_contract_changes_body_is_not() {
    assert_eq!(py(H0, &H0.replace("h0(x)", "h0(x, y)")), ["changed the signature of h0 (added a parameter: y): `def h0(x)` → `def h0(x, y)` [contract]"]);
    assert_eq!(py(H0, &H0.replace("def h0(x)", "def h0_v2(x)")), ["renamed h0 to h0_v2 [contract]"]);
    assert_eq!(py(H0, &H0.replace("return x + 3", "return (x + 3, x)")), ["changed what h0 returns: `return x + 3` → `return (x + 3, x)` [contract]"]);
    assert_eq!(py(H0, &H0.replace("    return", "    x = x * 1\n    return")), ["changed the body of h0"]);
    assert_eq!(py(H0, &H0.replace("h0(x)", "h0(y)")), ["changed the signature of h0 (changed its parameters): `def h0(x)` → `def h0(y)` [contract]"]);
    assert_eq!(py(H0, &H0.replace("# helper", "# the helper")), Vec::<String>::new(), "comments outside definitions are not changes");
}

#[test]
fn python_nested_returns_and_methods() {
    let src = "def outer(x):\n    def inner():\n        return 1\n    return inner\n\n\nclass Cart:\n    def total(self):\n        return 1\n\n    def empty(self):\n        return 0\n";
    assert_eq!(py(src, &src.replace("return 1\n    return inner", "return 2\n    return inner")), ["changed the body of outer"]);
    assert_eq!(
        py(src, &src.replace("def total(self):", "def total(self, tax):")),
        ["changed the signature of Cart.total (added a parameter: tax): `def total(self)` → `def total(self, tax)` [contract]"]
    );
}

#[test]
fn python_imports_and_top_level_code() {
    let m = "# module m0\nfrom pkg import h1\nimport os.path as p\n\n\ndef f(x):\n    return h1.h1(x)\n";
    assert_eq!(py(m, &m.replace("from pkg import h1", "from pkg import h1, h2")), ["added an import of h2"]);
    assert_eq!(py(m, &m.replace("from pkg import h1", "from lib import h1")), ["changed the import of h1 [contract]"]);
    assert_eq!(py(m, &m.replace("import os.path as p\n", "")), ["removed the import of p [contract]"]);
    assert_eq!(py(m, &format!("{m}\nprint(f(1))\n")), ["changed top-level code (before line 8)"]);
}

#[test]
fn typescript_parameters_return_types_export_lists_reexports() {
    let ts = "import { a } from './a';\nexport { b as c } from './b';\nexport function f(x: number): number {\n  return x;\n}\nconst g = (cb: () => void, y: string) => { return 1; };\nexport { g };\n";
    let d = |after: String| texts(symbol_diff(ts, &after, Lang::Typescript));
    assert_eq!(
        d(ts.replace("f(x: number)", "f(x: number, y = 2)")),
        ["changed the signature of f (added a parameter: y): `export function f(x: number): number` → `export function f(x: number, y = 2): number` [contract]"]
    );
    assert_eq!(
        d(ts.replace("): number", "): string")),
        ["changed the signature of f (changed its return type): `export function f(x: number): number` → `export function f(x: number): string` [contract]"]
    );
    assert_eq!(
        d(ts.replace("y: string)", "y: string, z: number)")),
        ["changed the signature of g (added a parameter: z): `const g = (cb: () => void, y: string) =>` → `const g = (cb: () => void, y: string, z: number) =>` [contract]"]
    );
    assert_eq!(d(ts.replace("export { b as c } from './b';\n", "")), ["stopped exporting c [contract]"]);
    assert_eq!(d(ts.replace("export { g };\n", "")), ["stopped exporting g [contract]"]);
    assert_eq!(d(ts.replace("return x;", "const q = 1;\n  return x;")), ["changed the body of f"]);
}

#[test]
fn judge_contract_changes_matter_to_readers_and_callers() {
    let sig = symbol_diff(H0, &H0.replace("h0(x)", "h0(x, y)"), Lang::Python).unwrap();
    let body = symbol_diff(H0, &H0.replace("    return", "    x = x * 1\n    return"), Lang::Python).unwrap();
    let empty = NameRefs::new(None);
    let mut caller_refs = NameRefs::new(None);
    let caller_src = format!("{}from pkg.h0 import h0\n\n\ndef f(x):\n    return h0(x)\n", "\n".repeat(11));
    caller_refs.add("pkg/m1.py", &caller_src, Lines::Ranges(&[[12, 18]]), AddOpts::default());
    // The same name, but a local function of the caller's own file: not a use of pkg/h0.py's h0.
    let mut shadow_refs = NameRefs::new(None);
    shadow_refs.add("pkg/m1.py", "def h0(x):\n    return x\n\n\ndef f(x):\n    return h0(x)\n", Lines::All, AddOpts::default());
    let fp = |reads: Option<HashSet<String>>, refs: &'static str, changes: Option<&[SymbolChange]>| -> (Option<HashSet<String>>, &'static str, Option<Vec<SymbolChange>>) {
        (reads, refs, changes.map(<[SymbolChange]>::to_vec))
    };
    let run = |changes: &[SymbolChange], spec: (Option<HashSet<String>>, &'static str, Option<Vec<SymbolChange>>)| {
        let refs = match spec.1 {
            "caller" => &caller_refs,
            "shadow" => &shadow_refs,
            _ => &empty,
        };
        let f = Footprint { file: "pkg/h0.py", def_texts: vec![], reads: spec.0, refs, changes: spec.2.as_deref() };
        judge(changes, &f)
    };
    let none = || fp(Some(HashSet::new()), "none", None);
    let reader = || fp(Some(HashSet::from(["h0".to_string()])), "none", None);
    let caller = || fp(Some(HashSet::new()), "caller", None);
    let shadow = || fp(Some(HashSet::new()), "shadow", None);
    let writer = || fp(Some(HashSet::new()), "none", Some(&body));
    let all = || fp(None, "none", None);
    assert!(!run(&sig, none()).relevant);
    assert_eq!(run(&sig, reader()).reason, Some(Reason::Reads));
    assert_eq!(run(&sig, caller()).where_, Some(Where { path: "pkg/m1.py".into(), range: Some([16, 16]) }));
    assert!(!run(&sig, shadow()).relevant, "a same-named local function is not a call of it");
    assert!(!run(&body, reader()).relevant, "a body change to a function I only read");
    assert!(!run(&body, caller()).relevant, "nor to one I call");
    assert_eq!(run(&body, writer()).reason, Some(Reason::Both));
    assert!(!run(&body, all()).relevant);
    assert_eq!(run(&sig, all()).reason, Some(Reason::Reads));
}
