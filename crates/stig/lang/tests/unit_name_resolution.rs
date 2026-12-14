//! A use of a name counts as a use of symbol S only when it resolves to S.

use std::collections::HashMap;

use mascc_stig_lang::references::{AddOpts, Lines, NameRefs};
use mascc_stig_lang::*;

#[derive(Default)]
struct Opts<'a> {
    lines: Option<Vec<Range>>,
    files: Option<HashMap<String, String>>,
    def_text: Option<&'a str>,
}

/// How `file`'s `content` (on `lines`, else all of it) uses `qualname` of `def_file`.
fn how(file: &str, content: &str, def_file: &str, qualname: &str, opts: Opts) -> Resolution {
    let files = opts.files.unwrap_or_default();
    let mut refs = NameRefs::new(Some(Box::new(move |p: &str| files.get(p).cloned())));
    let lines = match &opts.lines {
        Some(l) => Lines::Ranges(l),
        None => Lines::All,
    };
    refs.add(file, content, lines, AddOpts::default());
    let texts: Vec<Option<&str>> = opts.def_text.into_iter().map(Some).collect();
    refs.resolves(def_file, qualname, &texts)
}

fn def(t: &str) -> Opts<'_> {
    Opts { def_text: Some(t), ..Default::default() }
}

fn files(pairs: &[(&str, &str)]) -> HashMap<String, String> {
    pairs.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect()
}

const GATE: &str = "export function land(x: number): number {\n  return x;\n}\n";
use Resolution::{Maybe, No, Yes};

#[test]
fn a_module_local_constant_of_another_file_is_never_the_same_symbol() {
    let log = "const USAGE = 'mascc log';\nexport function run() {\n  console.log(USAGE);\n}\n";
    let history = "const USAGE = 'mascc history';\nexport function run() {\n  console.log(USAGE);\n}\n";
    assert_eq!(how("src/commands/history.ts", history, "src/commands/log.ts", "USAGE", def(log)), No);
    assert_eq!(how("src/commands/log.ts", log, "src/commands/log.ts", "USAGE", Opts::default()), Yes, "the file's own use");
}

#[test]
fn a_cli_command_in_a_string_is_not_the_function() {
    let t = "import { spawnSync } from 'node:child_process';\nspawnSync('mascc', ['land', '--target', 'main']);\nconst cmd = `mascc land`;\n";
    assert_eq!(how("test/gate.test.ts", t, "src/gate.ts", "land", def(GATE)), No);
}

#[test]
fn an_import_of_other_names_from_the_module_is_not_a_use() {
    let hook = "import { check, report } from './commands/check.js';\n\nexport function main() {\n  return check() + report();\n}\n";
    let d = "export function run() {}\nexport function check() { return 1; }\nexport function report() { return 2; }\n";
    assert_eq!(how("src/hook.ts", hook, "src/commands/check.ts", "run", def(d)), No);
    assert_eq!(how("src/hook.ts", hook, "src/commands/check.ts", "check", def(d)), Yes);
}

#[test]
fn a_test_files_local_helper_of_the_same_name_is_not_the_function() {
    let t = "async function land(wt: string) {\n  return wt;\n}\n\ntest('x', async () => {\n  await land('a');\n});\n";
    assert_eq!(how("test/merge.test.ts", t, "src/gate.ts", "land", def(GATE)), No);
}

#[test]
fn a_files_own_definition_shadows_another_modules() {
    let refresh = "function queue(db: number, n: number): void {\n  void db;\n}\n\nexport function sync() {\n  queue(1, 2);\n}\n";
    let live = "export function queue(db: number): void {\n  void db;\n}\n";
    assert_eq!(how("src/refresh.ts", refresh, "src/live.ts", "queue", def(live)), No);
}

#[test]
fn class_members_locals_are_not_it_this_and_typed_receivers_are() {
    let work = [
        "import { WorkImpl } from './sdk.js';",
        "export function f(db: number, session: string) {",
        "  const workspace = db + 1;",
        "  return [db, session, workspace];",
        "}",
        "export function g(work: WorkImpl) {",
        "  return work.db;",
        "}",
        "export function h(x: { db: number }) {",
        "  return x.db;",
        "}",
        "export function k() {",
        "  const w = new WorkImpl();",
        "  return w.session;",
        "}",
    ]
    .join("\n");
    let sdk = "export class WorkImpl {\n  db = 1;\n  session = \"\";\n  get() {\n    return this.db;\n  }\n}\n";
    let with = |l: Range| Opts { files: Some(files(&[("src/sdk.ts", sdk)])), lines: Some(vec![l]), ..Default::default() };
    assert_eq!(how("src/check.ts", &work, "src/sdk.ts", "WorkImpl.db", with([1, 5])), No, "locals and parameters named db");
    assert_eq!(how("src/check.ts", &work, "src/sdk.ts", "WorkImpl.db", with([6, 8])), Yes, "work: WorkImpl");
    assert_eq!(how("src/check.ts", &work, "src/sdk.ts", "WorkImpl.db", with([9, 11])), No, "a receiver of another type");
    assert_eq!(how("src/check.ts", &work, "src/sdk.ts", "WorkImpl.session", with([12, 15])), Yes, "new WorkImpl()");
    let lines = |l: Range| Opts { lines: Some(vec![l]), ..Default::default() };
    assert_eq!(how("src/sdk.ts", sdk, "src/sdk.ts", "WorkImpl.db", lines([4, 6])), Yes, "this.db inside the class");
    let py = "class Work:\n    def db(self):\n        return 1\n\n    def use(self):\n        return self.db()\n\n\ndef other(db):\n    return db()\n";
    assert_eq!(how("pkg/work.py", py, "pkg/work.py", "Work.db", lines([5, 6])), Yes, "self.db");
    assert_eq!(how("pkg/work.py", py, "pkg/work.py", "Work.db", lines([9, 10])), No, "a parameter named db");
}

#[test]
fn python_imports() {
    let d = "pkg/geometry.py";
    let h = |src: &str| how("pkg/report.py", src, d, "area", Opts::default());
    assert_eq!(h("from pkg.geometry import area\n\n\ndef f():\n    return area(1, 2)\n"), Yes);
    assert_eq!(h("import pkg.geometry\n\n\ndef f():\n    return pkg.geometry.area(1, 2)\n"), Yes);
    assert_eq!(h("from . import geometry\n\n\ndef f():\n    return geometry.area(1, 2)\n"), Yes);
    assert_eq!(h("from .geometry import area as a\n\n\ndef f():\n    return a(1, 2)\n"), Yes);
    assert_eq!(h("from other import area\n\n\ndef f():\n    return area(1, 2)\n"), No, "another module's area");
    assert_eq!(h("from .geometry import *\n\n\ndef f():\n    return area(1, 2)\n"), Yes, "a star import of the defining module");
    assert_eq!(h("from .shapes import *\n\n\ndef f():\n    return area(1, 2)\n"), Maybe, "a star import mascc does not follow");
}

#[test]
fn python_a_reexport_one_level_away() {
    let o = Opts { files: Some(files(&[("pkg/__init__.py", "from .geometry import area\n")])), ..Default::default() };
    assert_eq!(how("app.py", "from pkg import area\n\nprint(area(1, 2))\n", "pkg/geometry.py", "area", o), Yes);
}

#[test]
fn typescript_named_aliased_default_namespace_and_reexports() {
    let d = "src/gate.ts";
    let dt = "export function land() {}\nexport default function main() {}\n";
    assert_eq!(how("src/a.ts", "import { land } from './gate.js';\nland();\n", d, "land", def(dt)), Yes);
    assert_eq!(how("src/a.ts", "import { land as l } from './gate.js';\nl();\n", d, "land", def(dt)), Yes);
    assert_eq!(how("src/a.ts", "import * as gate from './gate.js';\ngate.land();\n", d, "land", def(dt)), Yes);
    assert_eq!(how("src/a.ts", "import m from './gate.js';\nm();\n", d, "main", def(dt)), Yes);
    assert_eq!(how("src/a.ts", "import { land } from './other.js';\nland();\n", d, "land", def(dt)), No);
    let fs = || files(&[("src/index.ts", "export { land as landNow } from './gate.js';\nexport * from './sdk.js';\n"), ("src/sdk.ts", "export function begin() {}\n"), (d, dt)]);
    let o = || Opts { files: Some(fs()), ..Default::default() };
    assert_eq!(how("src/b.ts", "import { landNow } from './index.js';\nlandNow();\n", d, "land", o()), Yes, "export {{ land as landNow }} from");
    assert_eq!(how("src/b.ts", "import { begin } from './index.js';\nbegin();\n", "src/sdk.ts", "begin", o()), Yes, "export * from");
    let via = Opts { files: Some(files(&[("src/index.ts", "import { land } from './gate.js';\nexport { land };\n"), (d, dt)])), ..Default::default() };
    assert_eq!(how("src/b.ts", "import { land } from './index.js';\nland();\n", d, "land", via), Yes, "import, then export");
}

#[test]
fn what_mascc_cant_resolve_is_maybe() {
    assert_eq!(how("src/a.js", "const m = require(name);\nm.land();\n", "src/gate.js", "land", Opts::default()), Maybe);
    assert_eq!(how("src/a.js", "const m = require('./gate.js');\nm.land();\n", "src/gate.js", "land", Opts::default()), Yes);
    let mut frag = NameRefs::new(None);
    frag.add("src/a.ts", "land(1);\n", Lines::All, AddOpts { fragment: true, ..Default::default() });
    assert_eq!(frag.resolves("src/gate.ts", "land", &[]), Maybe);
    assert_eq!(how("notes.txt", "call land here\n", "src/gate.ts", "land", Opts::default()), Maybe);
}

#[test]
fn names_by_line_resolves_every_line_as_names_in_does_alone() {
    let d = "export const KIND = { a: 'a' } as const;\nexport function label(k: string) { return k; }\nconst local = 1;\nexport { local as renamed };\n";
    let use_ = [
        "import { KIND, label as name, renamed } from '../src/names.js';",
        "import * as names from '../src/names.js';",
        "const KIND2 = KIND.a;",
        "name(KIND.a); names.label(names.KIND.a);",
        "function f(KIND: number) { return KIND; }",
        "console.log(renamed, label);",
        "",
    ]
    .join("\n");
    let d2 = d.replace("{ a: 'a' }", "{ a: 'a', b: 'b' }");
    let versions = [Some(d), Some(d2.as_str()), None];
    let n = use_.split('\n').count();
    let mut all = NameRefs::new(None);
    all.add("test/x.test.ts", &use_, Lines::All, AddOpts::default());
    let by_line = all.names_by_line("src/names.ts", &versions);
    for l in 1..=n {
        let mut alone = NameRefs::new(None);
        let r = [[l, l]];
        alone.add("test/x.test.ts", &use_, Lines::Ranges(&r), AddOpts::default());
        let mut a: Vec<String> = by_line.get(&l).map(|s| s.iter().cloned().collect()).unwrap_or_default();
        let mut b: Vec<String> = alone.names_in("src/names.ts", &versions).into_iter().collect();
        a.sort();
        b.sort();
        assert_eq!(a, b, "line {l}");
    }
    assert!(by_line.get(&4).is_some_and(|s| !s.is_empty()), "the uses resolve");
}
