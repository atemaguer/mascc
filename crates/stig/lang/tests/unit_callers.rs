//! Call sites of a changed definition, matched through imports, judged by arity,
//! keywords and the use of the value.

use std::collections::HashSet;

use mascc_stig_lang::callers::{accepts, call_sites, callee_changes, uses_peer_form, CalleeChange, Form, TypeUseVerdict, WorkLines};
use mascc_stig_lang::livesymbols::{symbol_diff, Before, Shape};
use mascc_stig_lang::Lang;

const H1: &str = "# helper h1\n\n\ndef h1(x):\n    return x + 5\n";

fn change_in(after: &str, file: &str, before: &str) -> Vec<CalleeChange> {
    let lang = if file.ends_with(".py") { Lang::Python } else { Lang::Typescript };
    callee_changes(file, &symbol_diff(before, after, lang).unwrap())
}

fn change(after: &str) -> Vec<CalleeChange> {
    change_in(after, "pkg/h1.py", H1)
}

fn one_in(after: &str, file: &str, before: &str) -> CalleeChange {
    let cs = change_in(after, file, before);
    assert_eq!(cs.len(), 1, "{:?}", cs.iter().map(|c| &c.text).collect::<Vec<_>>());
    cs.into_iter().next().unwrap()
}

fn one(after: &str) -> CalleeChange {
    one_in(after, "pkg/h1.py", H1)
}

fn form_str(f: Form) -> &'static str {
    match f {
        Form::Ok => "ok",
        Form::Unknown => "unknown",
        Form::Returns => "returns",
        Form::Old => "old",
    }
}

fn forms_with(c: &CalleeChange, caller: &str, src: &str, defs: &[&str]) -> Vec<String> {
    let defs: Vec<Option<&str>> = defs.iter().map(|d| Some(*d)).collect();
    call_sites(caller, src, c, &defs, None).iter().map(|s| format!("{}:{}", s.line, form_str(s.form))).collect()
}

fn forms(c: &CalleeChange, caller: &str, src: &str) -> Vec<String> {
    forms_with(c, caller, src, &[H1])
}

#[test]
fn which_changes_callers_must_follow() {
    assert!(change(&H1.replace("return x + 5", "return x + 6")).is_empty(), "a number is still a number");
    assert!(change(&H1.replace("    return", "    x = x * 1\n    return")).is_empty(), "a body change");
    let pair = one(&H1.replace("return x + 5", "return (x + 5, x)"));
    assert_eq!((pair.returns, pair.params.clone(), pair.removed), (true, None, false));
    assert_eq!(one(&H1.replace("return x + 5", "return x + 5, x")).change.shapes, Some(Before { before: Some(Shape::Number), after: Some(Shape::Pair) }), "a bare tuple is a pair");
    assert_eq!(one(&H1.replace("return x + 5", "return {\"value\": x + 5, \"x\": x}")).change.shapes.unwrap().after, Some(Shape::Dict));
    assert_eq!(one(&H1.replace("h1(x)", "h1(x, scale)")).params, Some(vec!["x".to_string(), "scale".to_string()]));
    let r = one(&H1.replace("def h1(", "def h1_v2("));
    assert_eq!((r.removed, r.renamed_to.as_deref()), (true, Some("h1_v2")));
    let typed = H1.replace("h1(x)", "h1(x) -> int");
    assert!(change(&typed).is_empty(), "declaring the type it already returned is no change");
    assert!(one_in(&typed.replace("-> int", "-> tuple[int, int]").replace("return x + 5", "return g(x)"), "pkg/h1.py", &typed).returns, "a return type is part of what it returns");
    let cls = "class Cart:\n    def total(self):\n        return 1\n";
    assert!(change_in(&cls.replace("total(self)", "total(self, tax)"), "pkg/cart.py", cls).is_empty(), "methods are called through objects mascc cannot resolve");
}

#[test]
fn returns_changed_only_when_both_shapes_or_types_known() {
    let f = |r: &str, sig: &str| format!("from pkg import h1\n\n\n{sig}\n    return {r}\n");
    let fp = |r: &str| f(r, "def f(x):");
    let judged = |a: &str, b: &str, file: &str| -> Vec<String> { change_in(b, file, a).into_iter().filter(|c| c.returns).map(|c| c.name).collect() };
    let m0 = "pkg/m0.py";
    assert_eq!(judged(&fp("x + 1"), &fp("(x + 1, 0)"), m0), ["f"], "a number to a pair");
    assert_eq!(judged(&fp("-x - 1"), &fp("[x]"), m0), ["f"], "a number to a list");
    assert!(judged(&fp("h1.h1(x)"), &fp("h1.h1(x)[0]"), m0).is_empty(), "a call to a call taken apart: both unknown");
    assert!(judged(&fp("2 * h1.h1(x) + 9"), &fp("2 * h1.h1(x)[0] + 9"), m0).is_empty(), "arithmetic on a call is unknown");
    assert!(judged(&fp("2 * h1.h1(x)[0] + 9"), &fp("2 * h1.h1(x)[\"value\"] + 9"), m0).is_empty(), "a string key is not a string");
    assert!(judged(&fp("x + 1"), &fp("h1.h1(x)"), m0).is_empty(), "known to unknown");
    assert!(judged(&fp("h1.h1(x)"), &fp("(x, 1)"), m0).is_empty(), "unknown to known");
    assert!(judged(&fp("x"), &fp("(x, 1)"), m0).is_empty(), "a name alone is unknown");
    assert_eq!(judged(&f("h1.h1(x)", "def f(x) -> int:"), &f("h1.h1(x)", "def f(x) -> tuple[int, int]:"), m0), ["f"], "a declared return type changed");
    let ts = |ty: &str, r: &str| format!("export function f(x: number){ty} {{\n  return {r};\n}}\n");
    assert_eq!(judged(&ts(": number", "g(x)"), &ts(": [number, number]", "g(x)"), "src/m.ts"), ["f"], "a TypeScript return type changed");
    assert!(judged(&ts("", "g(x)"), &ts(": number", "g(x)"), "src/m.ts").is_empty(), "a return type declared where there was none");
    assert_eq!(judged(&ts(": number", "x + 1"), &ts(": number", "[x + 1, 0]"), "src/m.ts"), ["f"], "the same declared type, but a number became an array");
}

#[test]
fn arity_and_keywords_against_the_new_parameters() {
    let p = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    let none: Vec<String> = vec![];
    let kw = |k: &str| vec![k.to_string()];
    let py = Lang::Python;
    assert_eq!(accepts(&p(&["x", "scale"]), 1, &none, false, py, "h1").ok, Some(false));
    assert!(accepts(&p(&["x", "scale"]), 1, &none, false, py, "h1").why.contains("does not pass scale, which h1 now needs"));
    assert_eq!(accepts(&p(&["x", "scale=1"]), 1, &none, false, py, "h1").ok, Some(true), "a default keeps the old call valid");
    assert_eq!(accepts(&p(&["x", "scale"]), 1, &kw("scale"), false, py, "h1").ok, Some(true));
    assert_eq!(accepts(&p(&["x", "*", "scale"]), 2, &none, false, py, "h1").ok, Some(false), "keyword-only");
    assert_eq!(accepts(&p(&["x", "*args"]), 3, &none, false, py, "h1").ok, Some(true));
    assert_eq!(accepts(&p(&["x"]), 1, &kw("y"), false, py, "h1").ok, Some(false));
    assert_eq!(accepts(&p(&["x", "**kw"]), 1, &kw("y"), false, py, "h1").ok, Some(true));
    assert_eq!(accepts(&p(&["x", "scale"]), 1, &none, true, py, "h1").ok, None, "a splat cannot be judged");
    assert_eq!(accepts(&p(&["x: number", "scale?: number"]), 1, &none, false, Lang::Typescript, "h1").ok, Some(true));
    assert_eq!(accepts(&p(&["x: number", "scale: number"]), 1, &none, false, Lang::Typescript, "h1").ok, Some(false));
    assert_eq!(accepts(&p(&["x", "scale = 1"]), 1, &none, false, Lang::Javascript, "h1").ok, Some(true));
}

#[test]
fn python_calls_matched_through_imports() {
    let c = one(&H1.replace("h1(x)", "h1(x, scale)"));
    let via_module = "from pkg import h1\n\n\ndef f(x):\n    return h1.h1(x) + h1.h1(x, 2)\n\n\ndef g(x):\n    return h1.h1(x, scale=3)\n";
    assert_eq!(forms(&c, "pkg/m10.py", via_module), ["5:old", "9:ok"], "one old call on line 5 is enough");
    assert_eq!(forms(&c, "pkg/m10.py", "from pkg.h1 import h1\n\n\ndef f(x):\n    return h1(x)\n"), ["1:unknown", "5:old"]);
    assert_eq!(forms(&c, "pkg/m10.py", "from pkg.h1 import h1 as g\n\n\ndef f(x):\n    return g(x)\n"), ["1:unknown", "5:old"], "an alias");
    assert_eq!(forms(&c, "pkg/m10.py", "import pkg.h1\n\n\ndef f(x):\n    return pkg.h1.h1(x)\n"), ["5:old"]);
    assert_eq!(forms(&c, "pkg/m10.py", "from . import h1\n\n\ndef f(x):\n    return h1.h1(x)\n"), ["5:old"], "a relative import");
    // Same name, other modules: pkg/other.py's h1, a local h1, an h1 that is never imported.
    let empty: Vec<String> = vec![];
    assert_eq!(forms(&c, "pkg/m12.py", "from pkg import other\n\n\ndef f(x):\n    return other.h1(x)\n"), empty);
    assert_eq!(forms(&c, "pkg/m12.py", "from pkg.other import h1\n\n\ndef f(x):\n    return h1(x)\n"), empty);
    assert_eq!(forms(&c, "pkg/m12.py", "def h1(x):\n    return x\n\n\ndef f(x):\n    return h1(x)\n"), empty);
    assert_eq!(forms(&c, "lib/m.py", "from lib import h1\n\n\ndef f(x):\n    return h1.h1(x)\n"), empty, "lib/h1.py is not pkg/h1.py");
}

#[test]
fn python_changed_return_value() {
    let c = one(&H1.replace("return x + 5", "return (x + 5, x)"));
    let src = "from pkg import h1\n\n\ndef f(x):\n    return h1.h1(x) * 2\n\n\ndef g(x):\n    h1.h1(x)\n    v, _ = h1.h1(x)\n    return h1.h1(x)[0] + v\n";
    assert_eq!(forms(&c, "pkg/m10.py", src), ["5:returns", "9:ok", "10:unknown", "11:unknown"]);
    let renamed = one(&H1.replace("def h1(", "def h1_v2("));
    assert_eq!(
        forms(&renamed, "pkg/m10.py", "from pkg.h1 import h1\nfrom pkg import h1 as hm\n\n\ndef f(x):\n    return h1(x) + hm.h1(x)\n"),
        ["1:old", "6:old"],
        "a rename breaks the import and every use"
    );
}

#[test]
fn changed_return_value_clashes() {
    let clashes = |c: &CalleeChange, caller: &str, src: &str, defs: &[&str]| -> Vec<String> {
        let defs: Vec<Option<&str>> = defs.iter().map(|d| Some(*d)).collect();
        call_sites(caller, src, c, &defs, None)
            .iter()
            .filter(|s| s.form == Form::Returns)
            .map(|s| format!("{}:{}", s.line, if s.clash { "clash" } else { "use" }))
            .collect()
    };
    let body = |lines: &[&str]| format!("from pkg import h1\n\n\ndef f(x, n, s):\n{}", lines.iter().map(|l| format!("    {l}\n")).collect::<String>());
    let uses = [
        "return h1.h1(x) + 8", "return 8 * (h1.h1(x))", "return -h1.h1(x)", "n += h1.h1(x)", "return h1.h1(x) < 3 <= n", "return h1.h1(x) == 6",
        "v = h1.h1(x)", "return g(h1.h1(x))", "return h1.h1(x)", "return h1.h1(x) in s", "return h1.h1(x) is None", "return h1.h1(x) or 0", "return not h1.h1(x)",
    ];
    let pair = one(&H1.replace("return x + 5", "return x + 5, x"));
    assert_eq!(
        clashes(&pair, "pkg/m10.py", &body(&uses), &[H1]),
        ["5:clash", "6:clash", "7:clash", "8:clash", "9:clash", "10:clash", "11:use", "12:use", "13:use", "14:use", "15:use", "16:use", "17:use"]
    );
    for ret in ["{\"value\": x + 5}", "[x + 5]", "\"x\"", "None"] {
        assert_eq!(clashes(&one(&H1.replace("return x + 5", &format!("return {ret}"))), "pkg/m10.py", &body(&["return h1.h1(x) + 8"]), &[H1]), ["5:clash"], "{ret}");
    }
    // From a pair to a number: arithmetic on it is what the new shape supports.
    let back = one_in(H1, "pkg/h1.py", &H1.replace("return x + 5", "return x + 5, x"));
    assert_eq!(clashes(&back, "pkg/m10.py", &body(&["return h1.h1(x) + 8"]), &[H1]), ["5:use"]);
    // TypeScript: binary and unary expressions, augmented assignment; not && / ?? / instanceof.
    let t = "export function h1(x: number) {\n  return x + 5;\n}\n";
    let tdict = one_in(&t.replace("return x + 5;", "return { value: x + 5 };"), "src/h1.ts", t);
    assert_eq!(tdict.change.shapes, Some(Before { before: Some(Shape::Number), after: Some(Shape::Dict) }));
    let src = "import { h1 } from './h1';\nlet n = 0;\nexport const a = h1(1) + 8;\nexport const b = -h1(1);\nn += h1(1);\nexport const c = h1(1) === 6;\nexport const d = h1(1) ?? 0;\nexport const e = h1(1) && 1;\n";
    assert_eq!(clashes(&tdict, "src/use.ts", src, &[t]), ["3:clash", "4:clash", "5:clash", "6:clash", "7:use", "8:use"]);
}

#[test]
fn typescript_named_aliased_namespace_imports() {
    let h = "export function h1(x: number): number {\n  return x + 5;\n}\n";
    let c = one_in(&h.replace("h1(x: number)", "h1(x: number, scale: number)"), "src/h1.ts", h);
    let src = "import { h1 } from './h1';\nimport { h1 as g } from './h1.js';\nimport * as m from './h1';\nimport { h1 as other } from './other';\n\nexport const a = h1(1) + g(1, 2) + m.h1(3) + other(1);\n";
    assert_eq!(forms_with(&c, "src/use.ts", src, &[h]), ["1:unknown", "2:unknown", "6:old"]);
    let sites = call_sites("src/use.ts", src, &c, &[Some(h)], None);
    assert!(sites.last().unwrap().why.contains("does not pass scale"));
    assert!(call_sites("src/use.ts", "import { h1 } from './other';\nh1(1);\n", &c, &[Some(h)], None).is_empty());
}

#[test]
fn uses_peer_form_which_version_a_work_uses() {
    // No case here reaches src/compat.ts's judgeTypeUse except "no change callers follow" (a body change, which compat
    // can't judge either): a judge that can't tell keeps the TypeScript expectations.
    let judge = |_: &str, _: &str, _: &str, _: &str, _: &str, _: &str, _: usize| -> Option<TypeUseVerdict> { None };
    let upf = |after: &str, name: &str, src: &str| -> Option<bool> {
        let lines: HashSet<usize> = (1..=src.split('\n').count()).collect();
        let work = [WorkLines { path: "pkg/m5.py", content: src, lines: &lines }];
        uses_peer_form("pkg/h2.py", Some(H2), Some(after), name, &work, false, &judge)
    };
    const H2: &str = "def h2(x):\n    return x + 2\n";
    let renamed = H2.replace("def h2(", "def h2_v2(");
    // A rename: the old name is the target's; the new name (a call, or an import) is the peer's.
    assert_eq!(upf(&renamed, "h2", "from pkg import h2\n\n\ndef f(x):\n    return h2.h2(x)\n"), Some(false));
    assert_eq!(upf(&renamed, "h2", "from pkg import h2\n\n\ndef f(x):\n    return h2.h2_v2(x)\n"), Some(true));
    assert_eq!(upf(&renamed, "h2", "from pkg.h2 import h2_v2\n"), Some(true), "an import of the new name");
    assert_eq!(upf(&renamed, "h2_v2", "from pkg.h2 import h2_v2\n"), Some(true), "asked by the new name (a peek)");
    assert_eq!(upf("", "h2", "from pkg.h2 import h2\nh2(1)\n"), Some(false), "a removal: the old name is the target's");
    // New parameters: a call that fits the target's is not dirty; one only the peer's accept is.
    let two = H2.replace("h2(x)", "h2(x, scale)");
    assert_eq!(upf(&two, "h2", "from pkg.h2 import h2\ny = h2(1)\n"), Some(false));
    assert_eq!(upf(&two, "h2", "from pkg.h2 import h2\ny = h2(1, 2)\n"), Some(true));
    assert_eq!(upf(&two, "h2", "from pkg.h2 import h2\ny = h2(*args)\n"), None, "a splat: can't tell");
    assert_eq!(upf(&two, "h2", "from pkg.h2 import h2\nys = map(h2, xs)\n"), None, "passed as a value: can't tell");
    assert_eq!(upf(&two, "h2", "from other import h2\ny = h2(1, 2)\n"), None, "another module's h2: no use matched");
    let kw = H2.replace("h2(x)", "h2(x, *, scale=1)");
    assert_eq!(upf(&kw, "h2", "from pkg.h2 import h2\ny = h2(1, scale=2)\n"), Some(true), "a keyword only the peer has");
    assert_eq!(upf(&kw, "h2", "from pkg.h2 import h2\ny = h2(1)\n"), Some(false), "fits both");
    // What it returns: a value taken apart that the target returns as a number is the peer's form.
    let pair = H2.replace("return x + 2", "return (x + 2, x)");
    assert_eq!(upf(&pair, "h2", "from pkg.h2 import h2\ny = h2(1)[0]\n"), Some(true));
    assert_eq!(upf(&pair, "h2", "from pkg.h2 import h2\ny = h2(1) + 8\n"), Some(false));
    assert_eq!(upf(&H2.replace("+ 2", "+ 3"), "h2", "from pkg.h2 import h2\ny = h2(1)\n"), None, "no change callers follow");
    // Only the given lines count.
    let src = "from pkg.h2 import h2\ny = h2(1, 2)\nz = h2(1)\n";
    let only3: HashSet<usize> = HashSet::from([3]);
    let work = [WorkLines { path: "pkg/m5.py", content: src, lines: &only3 }];
    assert_eq!(uses_peer_form("pkg/h2.py", Some(H2), Some(&two), "h2", &work, false, &judge), Some(false));
}

// mascc/drop-compat (2026-12-08): removing `def h1` made `post(kind=...)`-style keyword arguments named `h1` "calls".
#[test]
fn a_keyword_argument_named_like_the_definition_is_no_use_of_it() {
    let removed = one(&H1.replace("def h1(x):\n    return x + 5\n", "def other(x):\n    return x + 5\n"));
    assert!(removed.removed);
    let src = "from pkg.h1 import h1\n\n\ndef f(h1=None):\n    return h1\n\n\nf(h1=2)\nf(h1=h1(3))\nobj.h1(4)\n";
    assert_eq!(forms(&removed, "pkg/use.py", src), vec!["1:old", "9:old"]);
}
