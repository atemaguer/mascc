//! Compatibility of a definition's change with one use of it. No git, no store.

use std::collections::HashSet;

use mascc_stig_check::compat::{judge_use, judgement_text, judgement_text_default, severity_of, uses_peer_form, DefKind, JudgedSeverity, ResolvedUse, Verdict, MAX_JUDGEMENT_TEXT};
use mascc_stig_lang::callers::WorkLines;
use mascc_stig_lang::parse::parse_scope;

const FINDING_BEFORE: &str = "export type FindingKind = 'ww' | 'stale_read' | 'read_version_mismatch';
export type Severity = 'high' | 'medium' | 'low' | 'info';

export interface Finding {
  kind: FindingKind;
  severity: Severity;
  /** The transaction being validated. */
  txnId: number;
  /** Workspace-relative path (null for whole-transaction findings). */
  path: string | null;
  lines: [number, number] | null;
  otherLines: [number, number] | null;
  precision: 'lines' | 'symbol' | 'file' | 'unknown';
  live: boolean;
  other: { commits?: string[]; txnId?: number; sessionId?: string; workspaceRoot?: string } | null;
  callIds: number[];
  message: string;
  symbols?: string[];
  /** resting: the file defining the symbol (re-read it before fixing the line). */
  defPath?: string;
  /** breaks_callers: the calls that use the old form (line numbers of the merged result, or of the target). */
  callers?: Array<{ path: string; line: number; text: string }>;
}
";

fn finding_main() -> String {
    FINDING_BEFORE
        .replacen("/** resting: the file defining", "/** read_version_mismatch: the file defining", 1)
        .replacen("/** breaks_callers: the calls", "/** write_skew outgoing: the calls", 1)
        .replacen(
            "  callers?: Array<{ path: string; line: number; text: string }>;\n}",
            "  callers?: Array<{ path: string; line: number; text: string }>;
  /** write_skew: 'incoming' or 'outgoing'. */
  direction?: 'incoming' | 'outgoing';
  /** isolation_violation: which isolation was broken. */
  violation?: 'shared_workspace' | 'cross_workspace';
  /** The level of the finding's rule. */
  level?: 'error' | 'warn';
}",
            1,
        )
}

const DEF: &str = "src/types.ts";

fn at(path: &str, content: &str, line: usize) -> ResolvedUse {
    ResolvedUse::new(path, content, line)
}

/// A use on the line of `content` that contains `needle`.
fn on(path: &str, content: &str, needle: &str) -> ResolvedUse {
    let i = content.split('\n').position(|l| l.contains(needle)).unwrap_or_else(|| panic!("{needle}"));
    at(path, content, i + 1)
}

fn judge(def: &str, a: &str, b: &str, name: &str, u: &ResolvedUse) -> mascc_stig_check::compat::UseJudgement {
    judge_use(def, Some(a), Some(b), name, u)
}

const TXN50: &[(&str, &str, &str)] = &[
    ("test/merge-attribution.test.ts", "import type { Finding } from '../src/types.js';\n", "import type"),
    ("test/rules.test.ts", "import type { Finding } from '../src/types.js';\n", "import type"),
    ("test/check-format.test.ts", "import type { Finding } from '../src/types.js';\n", "import type"),
    ("test/diagnostic.test.ts", "import { type Finding } from '../src/types.js';\n", "import"),
    ("src/sdk.ts", "import type { Finding, Severity } from './types.js';\n", "import type"),
    ("test/rules.test.ts", "import type { Finding } from '../src/types.js';\nconst finding = (over: Partial<Finding> = {}): Finding => ({\n  kind: 'ww', severity: 'high', txnId: 1, path: 'a.ts', lines: null, otherLines: null, precision: 'lines',\n  live: false, other: null, callIds: [], message: 'm', ...over,\n});\n", "const finding"),
    ("test/check-format.test.ts", "import type { Finding } from '../src/types.js';\nconst finding = (over: Partial<Finding> = {}): Finding => ({\n  kind: 'ww', severity: 'high', txnId: 1, path: 'a.ts', lines: null, otherLines: null, precision: 'lines',\n  live: false, other: null, callIds: [], message: 'm', ...over,\n});\n", "const finding"),
    ("test/diagnostic.test.ts", "import type { Finding } from '../src/types.js';\nconst f: Finding = { kind: 'ww', severity: 'high', txnId: 1, path: 'a.ts', lines: null, otherLines: null, precision: 'lines', live: false, other: null, callIds: [], message: 'm' };\n", "const f"),
    ("src/sdk.ts", "import type { Finding } from './types.js';\nexport interface Options {\n  blocking?: (f: Finding) => boolean;\n}\n", "blocking?"),
    ("src/diagnostic.ts", "import type { Finding } from './types.js';\ninterface In {\n  blocking?: (f: Finding) => boolean;\n}\n", "blocking?"),
    ("src/rules.ts", "import type { Finding } from './types.js';\nexport function isBlocking(f: Finding, rejectOn: string[]): boolean {\n  return rejectOn.includes(f.kind);\n}\n", "export function isBlocking"),
    ("src/gate.ts", "import type { Finding } from './types.js';\nexport function isBlocking(f: Finding, rejectOn: Set<string>) { return rejectOn.has(f.severity); }\n", "export function isBlocking"),
    ("test/merge-attribution.test.ts", "import type { Finding } from '../src/types.js';\nconst out = JSON.parse(stdout) as { transactions: Array<{ findings: Finding[] }> };\n", "JSON.parse"),
    ("test/check-notify.test.ts", "import type { Finding } from '../src/types.js';\nconst r = JSON.parse(res.stdout) as { transactions: Array<{ findings: Finding[] }> };\n", "JSON.parse"),
    ("test/landable.test.ts", "import type { Finding } from '../src/types.js';\nconst { transactions } = JSON.parse(o) as { transactions: Array<{ findings: Finding[] }> };\n", "JSON.parse"),
    ("src/notify-findings.ts", "import type { Finding } from './types.js';\nexport function queue(fs: Finding[]): number { return fs.length; }\n", "export function queue"),
    ("src/history.ts", "import type { Finding } from './types.js';\nlet last: Finding | null = null;\n", "let last"),
    ("src/format.ts", "import type { Finding } from './types.js';\nconst byKind = new Map<string, Finding[]>();\n", "const byKind"),
    ("src/api.ts", "export type { Finding } from './types.js';\n", "export type"),
    ("src/live.ts", "import type { Finding } from './types.js';\nconst sorted = (xs: Finding[]) => [...xs].sort((a, b) => a.txnId - b.txnId);\n", "const sorted"),
    ("test/rules.test.ts", "import type { Finding } from '../src/types.js';\nfunction mk(kind: Finding['kind']): Finding { return { kind, severity: 'high', txnId: 1, path: null, lines: null, otherLines: null, precision: 'lines', live: false, other: null, callIds: [], message: '' }; }\n", "function mk"),
];

fn all_lines(content: &str) -> HashSet<usize> {
    (1..=content.split('\n').count()).collect()
}

#[test]
fn txn_50_replayed_optional_fields_and_reworded_comments_are_compatible() {
    let main = finding_main();
    assert_eq!(TXN50.len(), 21);
    for (path, content, needle) in TXN50 {
        let j = judge(DEF, FINDING_BEFORE, &main, "Finding", &on(path, content, needle));
        assert_eq!(j.verdict, Verdict::Compatible, "{path} {needle}: {j:?}");
        assert_eq!(severity_of(&j), None);
        assert!(j.change.contains("`Finding` gained optional fields `direction`, `violation`, `level`"), "{}", j.change);
    }
    for (path, content, _) in TXN50 {
        let lines = all_lines(content);
        let work = [WorkLines { path, content, lines: &lines }];
        assert_ne!(uses_peer_form(DEF, Some(FINDING_BEFORE), Some(&main), "Finding", &work, false), Some(true), "{path}");
    }
}

#[test]
fn txn_50_in_a_parse_scope_gives_the_same() {
    let main = finding_main();
    parse_scope(|| {
        for (path, content, needle) in TXN50 {
            assert_eq!(judge(DEF, FINDING_BEFORE, &main, "Finding", &on(path, content, needle)).verdict, Verdict::Compatible, "{path}");
        }
    });
}

#[test]
fn a_required_field_added_breaks_a_construction_without_it_not_a_type_annotation() {
    let required = FINDING_BEFORE.replacen("  message: string;\n", "  message: string;\n  rule: string;\n", 1);
    let build = "import type { Finding } from '../src/types.js';\nconst f: Finding = { kind: 'ww', severity: 'high', txnId: 1, path: null, lines: null, otherLines: null, precision: 'lines', live: false, other: null, callIds: [], message: '' };\n";
    let j = judge(DEF, FINDING_BEFORE, &required, "Finding", &on("src/a.ts", build, "const f"));
    assert_eq!(j.verdict, Verdict::Breaks);
    assert_eq!(severity_of(&j), Some(JudgedSeverity::High));
    assert!(j.use_.contains("builds a `Finding` without `rule`"), "{}", j.use_);
    assert!(j.change.contains("gained required field `rule`"), "{}", j.change);
    for shape in ["(o: Partial<Finding> = {}): Finding => ({ ...o, rule: \"r\" })", "x satisfies Finding", "function g(f: Finding): string { return f.message; }"] {
        let content = format!("import type {{ Finding }} from '../src/types.js';\nconst z = {shape};\n");
        let v = judge(DEF, FINDING_BEFORE, &required, "Finding", &on("src/b.ts", &content, "const z"));
        assert_ne!(v.verdict, Verdict::Breaks, "{shape}: {v:?}");
    }
    let annotated = judge(DEF, FINDING_BEFORE, &required, "Finding", &on("src/b.ts", "import type { Finding } from '../src/types.js';\nexport function f(x: Finding): void {}\n", "export function"));
    assert_eq!(annotated.verdict, Verdict::Compatible);
    assert_eq!(annotated.use_, "uses `Finding` as a type only");
    let spread = judge(DEF, FINDING_BEFORE, &required, "Finding", &on("src/c.ts", "import type { Finding } from '../src/types.js';\nconst mk = (o: Finding): Finding => ({ ...o, message: 'x' });\n", "const mk"));
    assert_eq!(spread.verdict, Verdict::Unknown);
    assert_eq!(severity_of(&spread), Some(JudgedSeverity::Medium));
    assert!(judgement_text_default(&spread, "main").ends_with("may be affected"));
    for content in [
        "import type { Finding } from './t.js';\nconst f = { kind: 'ww' } satisfies Finding;\n",
        "import type { Finding } from './t.js';\nfunction mk(): Finding { return { kind: 'ww' }; }\n",
    ] {
        assert_eq!(judge(DEF, FINDING_BEFORE, &required, "Finding", &at("src/d.ts", content, 2)).verdict, Verdict::Breaks, "{content}");
    }
}

#[test]
fn a_field_removed_breaks_an_access_of_it_not_other_uses() {
    let start = FINDING_BEFORE.find("  /** breaks_callers").unwrap();
    let end = FINDING_BEFORE[start..].find("}>;\n").unwrap() + start + 4;
    let removed = format!("{}{}", &FINDING_BEFORE[..start], &FINDING_BEFORE[end..]);
    let read = "import type { Finding } from './types.js';\nconst calls = (f: Finding) => f.callers ?? [];\n";
    let j = judge(DEF, FINDING_BEFORE, &removed, "Finding", &on("src/a.ts", read, "const calls"));
    assert_eq!(j.verdict, Verdict::Breaks);
    assert_eq!(j.change, "removed `Finding.callers`");
    assert_eq!(j.use_, "reads `f.callers`");
    assert_eq!(judgement_text_default(&j, "main"), "main: removed `Finding.callers`; your line reads `f.callers`");
    let destructure = "import type { Finding } from './types.js';\nconst { callers }: Finding = x;\n";
    assert_eq!(judge(DEF, FINDING_BEFORE, &removed, "Finding", &on("src/a.ts", destructure, "const {")).verdict, Verdict::Breaks);
    let other = "import type { Finding } from './types.js';\nconst msg = (f: Finding) => f.message;\n";
    assert_eq!(judge(DEF, FINDING_BEFORE, &removed, "Finding", &on("src/a.ts", other, "const msg")).verdict, Verdict::Compatible);
    let retyped = FINDING_BEFORE.replacen("  message: string;", "  message: string[];", 1);
    assert_eq!(judge(DEF, FINDING_BEFORE, &retyped, "Finding", &on("src/a.ts", other, "const msg")).verdict, Verdict::Breaks);
}

#[test]
fn a_comment_only_change_is_compatible_with_every_use_also_of_a_function() {
    let commented = FINDING_BEFORE
        .replacen("/** The transaction being validated. */", "/** The transaction under validation (txn #). */", 1)
        .replacen("  live: boolean;", "  live: boolean; // uncommitted work", 1);
    let uses = "import type { Finding } from './types.js';\nconst x = (f: Finding) => f.live;\n";
    assert_eq!(judge(DEF, FINDING_BEFORE, &commented, "Finding", &at("src/a.ts", uses, 2)).verdict, Verdict::Compatible);
    let fn_before = "export function run(\n  a: number, // the count\n): number { return a; }\n";
    let fn_after = "export function run(\n  a: number, // how many\n): number { return a; }\n";
    let j = judge("src/run.ts", fn_before, fn_after, "run", &at("src/b.ts", "import { run } from './run.js';\nrun(1, 2);\n", 2));
    assert_eq!(j.verdict, Verdict::Compatible);
    assert!(j.change.contains("only comments or whitespace"));
}

#[test]
fn functions_keep_their_parameter_judgement() {
    let a = "export function scale(a: number, k: number) { return a * k; }\n";
    let b = "export function scale(a: number, k: number, digits: number) { return a * k; }\n";
    let use_ = |call: &str| at("src/u.ts", &format!("import {{ scale }} from './s.js';\nconst y = {call};\n"), 2);
    let old = judge("src/s.ts", a, b, "scale", &use_("scale(1, 2)"));
    assert_eq!(old.verdict, Verdict::Breaks);
    assert_eq!(old.kind, DefKind::Function);
    assert_eq!(old.use_, "uses `scale` as `export function scale(a: number, k: number)`");
    assert_eq!(judge("src/s.ts", a, b, "scale", &use_("scale(1, 2, 3)")).verdict, Verdict::Compatible);
    let value = judge("src/s.ts", a, b, "scale", &use_("[1].map(scale)"));
    assert_eq!(value.verdict, Verdict::Unknown);
    assert_eq!(severity_of(&value), Some(JudgedSeverity::High));
}

#[test]
fn unions_and_enums() {
    let a = "export type Kind = 'ww' | 'stale_read';\nexport enum Mode { Read, Write }\n";
    let b = "export type Kind = 'ww' | 'stale_read' | 'phantom';\nexport enum Mode { Read, Write, Both }\n";
    let c = "export type Kind = 'ww';\nexport enum Mode { Read }\n";
    let u = |line: &str| at("src/u.ts", &format!("import {{ type Kind, Mode }} from './k.js';\n{line}\n"), 2);
    assert_eq!(judge("src/k.ts", a, b, "Kind", &u("const k: Kind = \"ww\";")).verdict, Verdict::Compatible);
    assert_eq!(judge("src/k.ts", a, b, "Kind", &u("const label: Record<Kind, string> = { ww: \"w\", stale_read: \"s\" };")).verdict, Verdict::Unknown);
    assert_eq!(judge("src/k.ts", a, c, "Kind", &u("const k: Kind = 'stale_read';")).verdict, Verdict::Breaks);
    assert_eq!(judge("src/k.ts", a, c, "Kind", &u("const k: Kind = 'ww';")).verdict, Verdict::Compatible);
    assert_eq!(judge("src/k.ts", a, b, "Mode", &u("const m = Mode.Read;")).verdict, Verdict::Compatible);
    assert_eq!(judge("src/k.ts", a, c, "Mode", &u("const m = Mode.Write;")).verdict, Verdict::Breaks);
    let j = judge("src/k.ts", "export type Id = string;\n", "export type Id = number;\n", "Id", &at("src/u.ts", "import type { Id } from './k.js';\nconst id: Id = 'x';\n", 2));
    assert_eq!(j.verdict, Verdict::Unknown);
    assert_eq!(severity_of(&j), Some(JudgedSeverity::Medium));
    assert_eq!(
        judge("src/k.ts", "export type Id = string;\n", "export type Id = number;\n", "Id", &at("src/u.ts", "import type { Id } from './k.js';\n", 1)).verdict,
        Verdict::Compatible
    );
}

#[test]
fn python_dataclasses_and_classes() {
    let a = "from dataclasses import dataclass\n\n\n@dataclass\nclass Point:\n    x: int\n    y: int\n";
    let with_default = format!("{a}    z: int = 0\n");
    let required = format!("{a}    z: int\n");
    let use_ = |line: &str| at("pkg/u.py", &format!("from pkg.geo import Point\n{line}\n"), 2);
    assert_eq!(judge("pkg/geo.py", a, &with_default, "Point", &use_("p = Point(1, 2)")).verdict, Verdict::Compatible);
    let j = judge("pkg/geo.py", a, &required, "Point", &use_("p = Point(1, 2)"));
    assert_eq!(j.verdict, Verdict::Breaks);
    assert!(j.use_.contains("constructs a `Point`: does not pass z"), "{}", j.use_);
    assert_eq!(judge("pkg/geo.py", a, &required, "Point", &use_("p = Point(1, 2, z=3)")).verdict, Verdict::Compatible);
    assert_eq!(judge("pkg/geo.py", a, &required, "Point", &use_("def f(p: Point) -> int: return 1")).verdict, Verdict::Compatible);
    let no_y = "from dataclasses import dataclass\n\n\n@dataclass\nclass Point:\n    x: int\n    y: int = 0\n    w: int = 0\n";
    let dropped = no_y.replacen("    y: int = 0\n", "", 1);
    assert_eq!(judge("pkg/geo.py", no_y, &dropped, "Point", &use_("v = Point(1).y")).verdict, Verdict::Breaks);
    assert_eq!(judge("pkg/geo.py", no_y, &dropped, "Point", &use_("v = Point(1).x")).verdict, Verdict::Compatible);
    let plain = "class Cart:\n    def __init__(self, items):\n        self.items = items\n";
    let plain2 = "class Cart:\n    def __init__(self, items, owner):\n        self.items = items\n";
    assert_eq!(judge("pkg/cart.py", plain, plain2, "Cart", &at("pkg/u.py", "from pkg.cart import Cart\nc = Cart([])\n", 2)).verdict, Verdict::Breaks);
    assert_eq!(judge("pkg/cart.py", plain, plain2, "Cart", &at("pkg/u.py", "from pkg.cart import Cart\nc = Cart([], None)\n", 2)).verdict, Verdict::Compatible);
}

#[test]
fn dirty_reads_of_a_type_only_a_use_of_what_the_peer_alone_has_is_the_peers_form() {
    let peer = FINDING_BEFORE.replacen("  message: string;\n", "  message: string;\n  rule?: string;\n", 1);
    let lines: HashSet<usize> = [2].into_iter().collect();
    let check = |line: &str| {
        let content = format!("import type {{ Finding }} from './types.js';\n{line}\n");
        let work = [WorkLines { path: "src/u.ts", content: &content, lines: &lines }];
        uses_peer_form(DEF, Some(FINDING_BEFORE), Some(&peer), "Finding", &work, false)
    };
    assert_eq!(check("const r = (f: Finding) => f.rule;"), Some(true));
    assert_eq!(check("const r = (f: Finding) => f.message;"), Some(false));
}

#[test]
fn a_findings_text_is_bounded_and_never_prints_the_definition() {
    let many: Vec<String> = (0..40).map(|i| format!("  field_with_a_rather_long_name_{i}: string;")).collect();
    let a = "export interface Big {\n  id: number;\n}\n";
    let b = format!("export interface Big {{\n{}\n}}\n", many.join("\n"));
    let j = judge("src/big.ts", a, &b, "Big", &at("src/u.ts", "import type { Big } from './big.js';\nconst b: Big = { id: 1 };\n", 2));
    assert_eq!(j.verdict, Verdict::Breaks);
    let text = judgement_text_default(&j, "main");
    assert!(text.chars().count() <= MAX_JUDGEMENT_TEXT, "{}: {text}", text.len());
    assert!(!text.contains("interface Big"), "{text}");
    assert_eq!(j.diff, None, "a diff longer than 8 lines is left out");
    let small = judge(DEF, FINDING_BEFORE, &FINDING_BEFORE.replacen("  live: boolean;", "  live: boolean;\n  rule?: string;", 1), "Finding", &at("src/u.ts", "import type { Finding } from './types.js';\n", 1));
    assert_eq!(small.diff, Some(vec!["+  rule?: string;".to_string()]));
    assert!(judgement_text(&j, "main", "your change").starts_with("main: "));
}

const ENV_BEFORE: &str = "export const ENV = {
  home: 'MASCC_HOME',
  agent: 'MASCC_AGENT',
  hookMarker: 'MASCC_HOOK',
} as const;
export const POLICY = { reads: ['read-set'], landing: { validate: true } };
";

#[test]
fn a_constant_object_literal() {
    let env_after = ENV_BEFORE.replacen("  hookMarker: 'MASCC_HOOK',\n", "  hookMarker: 'MASCC_HOOK',\n  hookSpentMs: 'MASCC_HOOK_SPENT_MS',\n  syncBudgetMs: 'MASCC_SYNC_BUDGET_MS',\n", 1);
    let use_ = |line: &str| at("test/u.ts", &format!("import {{ ENV, POLICY }} from './names.js';\n{line}\n"), 2);
    for line in ["const a = process.env[ENV.agent];", "const m = ENV['hookMarker'];", "const { home, agent } = ENV;", "const all = Object.values(ENV);", "import { ENV } from './names.js';"] {
        let j = judge("test/names.ts", ENV_BEFORE, &env_after, "ENV", &use_(line));
        assert_eq!(j.verdict, Verdict::Compatible, "{line}: {j:?}");
        assert_eq!(j.kind, DefKind::Members);
        assert_eq!(severity_of(&j), None);
        assert_eq!(j.change, "`ENV` gained `hookSpentMs`, `syncBudgetMs`");
    }
    let removed = ENV_BEFORE.replacen("  agent: 'MASCC_AGENT',\n", "", 1);
    let r = judge("test/names.ts", ENV_BEFORE, &removed, "ENV", &use_("const a = process.env[ENV.agent];"));
    assert_eq!(r.verdict, Verdict::Breaks);
    assert_eq!(r.change, "removed `ENV.agent`");
    assert_eq!(r.use_, "reads `ENV.agent`");
    for line in ["const a = ENV['agent'];", "const { agent } = ENV;"] {
        assert_eq!(judge("test/names.ts", ENV_BEFORE, &removed, "ENV", &use_(line)).verdict, Verdict::Breaks, "{line}");
    }
    assert_eq!(judge("test/names.ts", ENV_BEFORE, &removed, "ENV", &use_("const h = ENV.home;")).verdict, Verdict::Compatible);
    let changed = ENV_BEFORE.replacen("'MASCC_HOME'", "'MASCC_ROOT'", 1).replacen("validate: true", "validate: false", 1);
    let c = judge("test/names.ts", ENV_BEFORE, &changed, "ENV", &use_("const h = ENV.home;"));
    assert_eq!(c.verdict, Verdict::Breaks);
    assert!(c.change.contains("changed the value of `ENV.home`"), "{}", c.change);
    assert_eq!(judge("test/names.ts", ENV_BEFORE, &changed, "ENV", &use_("const a = ENV.agent;")).verdict, Verdict::Compatible);
    assert_eq!(judge("test/names.ts", ENV_BEFORE, &changed, "POLICY", &use_("const v = POLICY.landing.validate;")).verdict, Verdict::Breaks);
    assert_eq!(judge("test/names.ts", ENV_BEFORE, &changed, "POLICY", &use_("const r = POLICY.reads;")).verdict, Verdict::Compatible);
    for (x, y) in [
        ("export const E = { a: 1 } satisfies Record<string, number>;\n", "export const E = { a: 1, b: 2 } satisfies Record<string, number>;\n"),
        ("export const E = ({ a: 1 });\n", "export const E = ({ a: 1, b: 2 });\n"),
    ] {
        let mut u = at("src/u.ts", "import { E as F } from './e.js';\nconst v = F.a;\n", 2);
        u.local = Some("F".into());
        assert_eq!(judge("src/e.ts", x, y, "E", &u).verdict, Verdict::Compatible, "{x}");
    }
    for (x, y) in [("export const E = { ...BASE, a: 1 };\n", "export const E = { ...BASE, a: 1, b: 2 };\n"), ("export const E = { [K]: 1 };\n", "export const E = { [K]: 1, b: 2 };\n")] {
        let j = judge("src/e.ts", x, y, "E", &at("src/u.ts", "import { E } from './e.js';\nconst v = E.a;\n", 2));
        assert_eq!(j.verdict, Verdict::Unknown, "{x}");
        assert_eq!(j.kind, DefKind::Other, "{x}");
    }
}

#[test]
fn a_python_module_level_dict_literal() {
    let a = "ENV = {\n    'home': 'MASCC_HOME',\n    'agent': 'MASCC_AGENT',\n}\n";
    let added = a.replacen("}\n", "    'hook_spent_ms': 'MASCC_HOOK_SPENT_MS',\n}\n", 1);
    let removed = a.replacen("    'agent': 'MASCC_AGENT',\n", "", 1);
    let use_ = |line: &str| at("pkg/u.py", &format!("from pkg.names import ENV\n{line}\n"), 2);
    assert_eq!(judge("pkg/names.py", a, &added, "ENV", &use_("x = os.environ[ENV['agent']]")).verdict, Verdict::Compatible);
    assert_eq!(judge("pkg/names.py", a, &removed, "ENV", &use_("x = ENV['agent']")).verdict, Verdict::Breaks);
    assert_eq!(judge("pkg/names.py", a, &removed, "ENV", &use_("x = ENV.get('agent')")).verdict, Verdict::Breaks);
    assert_eq!(judge("pkg/names.py", a, &removed, "ENV", &use_("x = ENV['home']")).verdict, Verdict::Compatible);
    let splat = "ENV = {**BASE, 'a': 1}\n";
    assert_eq!(judge("pkg/names.py", splat, &splat.replacen('}', ", 'b': 2}", 1), "ENV", &use_("x = ENV['a']")).kind, DefKind::Other);
}

#[test]
fn class_keys_compare_fields_and_constructors() {
    use mascc_stig_check::compat::class_key;
    let a = "from dataclasses import dataclass\n\n\n@dataclass\nclass Point:\n    x: int\n    y: int = 0\n";
    let k = class_key("pkg/geo.py", Some(a), "Point").unwrap();
    assert_eq!(k, r#"["@ dataclass ",["x:int","y?:int"],["x","y=…"]]"#);
    assert_eq!(class_key("pkg/geo.py", Some(&a.replace("    y: int = 0\n", "    # a comment\n    y: int = 0\n")), "Point").as_deref(), Some(k.as_str()));
    assert_eq!(class_key("pkg/geo.py", Some(a), "Nope"), None);
}
