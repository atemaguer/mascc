//! Unit tests of the references module.

use mascc_stig_lang::*;

type Ref = (usize, String, Option<String>);

fn refs(source: &str, lang: Lang) -> Vec<Ref> {
    interface_references(source, lang).lines.values().flatten().map(|r| (r.line, r.name.clone(), r.source.clone())).collect()
}

fn r(line: usize, name: &str, source: Option<&str>) -> Ref {
    (line, name.to_string(), source.map(str::to_string))
}

#[test]
fn references_are_parsed_tokens_not_prose_in_literals_and_comments() {
    for lang in [Lang::Typescript, Lang::Tsx, Lang::Javascript] {
        let src = [
            "// A",
            "/* A",
            "A */",
            "const pattern = /[A-Z]+/;",
            "const text = \"A\";",
            "const template = `A ${A}`;",
            "const object = { A: \"A\" };",
            "object.A;",
        ]
        .join("\n");
        assert_eq!(refs(&src, lang), vec![r(6, "A", None), r(8, "object", None)], "{lang:?}");
    }
    assert_eq!(refs("# A\n\"\"\"A\"\"\"\ntext = f\"A {A}\"\n", Lang::Python), vec![r(3, "A", None)]);
}

#[test]
fn lexical_scope_distinguishes_module_dependency_from_locals() {
    let source = [
        "const A = 1;",
        "function reads() { return A; }",
        "function shadows(A: number) { return A; }",
        "const arrow = A => A;",
        "{ const A = 2; console.log(A); }",
        "function destructures({ A }: { A: number }) { return A; }",
        "const recursive = function A() { return A(); };",
        "function generic<A>(x: A): A { return x; }",
        "type Generic<A> = { value: A };",
        "A;",
    ]
    .join("\n");
    let uses: Vec<Ref> = refs(&source, Lang::Typescript).into_iter().filter(|x| x.1 == "A").collect();
    assert_eq!(uses, vec![r(2, "A", None), r(10, "A", None)]);
    assert_eq!(refs("A = 1\ndef reads():\n    return A\ndef shadows(A):\n    return A\n", Lang::Python), vec![r(3, "A", None)]);
}

#[test]
fn imports_aliases_namespaces_defaults_and_exports_keep_original_names() {
    let source = [
        "import { A as alias } from './api.js';",
        "import * as api from './api.js';",
        "import run from './run.js';",
        "alias;",
        "api.A;",
        "run();",
        "function shadows(alias: number) { return alias; }",
        "export { alias as exposed };",
        "export const LOCAL = 1;",
    ]
    .join("\n");
    let index = interface_references(&source, Lang::Typescript);
    let imported: Vec<Ref> = refs(&source, Lang::Typescript).into_iter().filter(|x| x.2.is_some()).collect();
    assert_eq!(
        imported,
        vec![
            r(1, "A", Some("./api.js")),
            r(3, "default", Some("./run.js")),
            r(4, "A", Some("./api.js")),
            r(5, "A", Some("./api.js")),
            r(6, "default", Some("./run.js")),
            r(8, "A", Some("./api.js")),
        ]
    );
    let exports: Vec<(String, String)> = index.exports.into_iter().collect();
    assert_eq!(exports, vec![("exposed".into(), "alias".into()), ("LOCAL".into(), "LOCAL".into())]);
}

#[test]
fn python_named_and_module_imports_resolve_aliases_and_namespace_calls() {
    let src = ["from app import foo as call", "from pkg import m1", "import pkg.m2 as m", "call(1)", "m1.foo(1)", "m.foo(1)", "def shadow(call):", "    return call(1)"].join("\n");
    assert_eq!(
        refs(&src, Lang::Python),
        vec![
            r(1, "foo", Some("app")),
            r(2, "m1", Some("pkg")),
            r(4, "foo", Some("app")),
            r(5, "m1.foo", Some("pkg")),
            r(5, "foo", Some("pkg.m1")),
            r(5, "m1", Some("pkg")),
            r(6, "foo", Some("pkg.m2")),
        ]
    );
}

#[test]
fn known_class_members_keep_their_owner() {
    let source = [
        "const A = 1;",
        "class C { A(x: number) { return x; } run() { return this.A(1); } }",
        "C.A(1);",
        "import { C as Imported } from './api.js';",
        "Imported.A(1);",
    ]
    .join("\n");
    let uses: Vec<Ref> = refs(&source, Lang::Typescript).into_iter().filter(|x| x.1 == "C.A").collect();
    assert_eq!(uses, vec![r(2, "C.A", None), r(3, "C.A", None), r(5, "C.A", Some("./api.js"))]);
}

#[test]
fn module_matching_uses_paths() {
    assert!(imported_file("src/use.ts", "./app.js", Lang::Typescript, "src/app.ts"));
    assert!(imported_file("src/use.ts", "./app", Lang::Typescript, "src/app/index.ts"));
    assert!(!imported_file("src/use.ts", "./app.js", Lang::Typescript, "test/app.ts"));
    assert!(!imported_file("src/use.ts", "app", Lang::Typescript, "src/app.ts"));
    assert!(imported_file("src/use.py", "app", Lang::Python, "src/app.py"));
    assert!(imported_file("src/use.py", "pkg.m1", Lang::Python, "src/pkg/m1.py"));
    assert!(imported_file("src/pkg/use.py", ".app", Lang::Python, "src/pkg/app.py"));
    assert!(!imported_file("src/pkg/use.py", ".app", Lang::Python, "src/other/app.py"));
}
