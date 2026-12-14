//! Symbol-level changes between two versions of a file and their relevance to another work.
//! The hook judges a peer's uncommitted change by the symbols it changed (a function's
//! signature, what it returns, its body; what a module imports or exports) against what the recipient read, the
//! names its edits reference, and what it changed too.
//!
//! The store side (`LiveSymbols`) reads accesses through mascc-stig-core's `LiveStore` trait (implemented by mascc-stig-store's
//! `SqliteStore`), so this crate needs no database.

use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tree_sitter::Node;

use mascc_stig_core::workspace::{Content, Workspace};

use crate::extract::blob_oid;
use crate::js::{find_word, norm};
use crate::linediff::changed_ranges;
use crate::parse::{can_parse_source, end_line, field, lang_for, line, memo_parsed, named_children, text, Lang, MAX_SYMBOL_SOURCE_BYTES};
use crate::references::{NameRefs, Resolution};
use crate::symbols::{symbols_rc, SymbolKind};
use crate::Range;

/// What a changed symbol is: a definition, an import or export, or top-level code.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ChangeKind {
    Function,
    Class,
    Method,
    Variable,
    Type,
    Import,
    Export,
    Module,
}

impl From<SymbolKind> for ChangeKind {
    fn from(k: SymbolKind) -> Self {
        match k {
            SymbolKind::Function => ChangeKind::Function,
            SymbolKind::Class => ChangeKind::Class,
            SymbolKind::Method => ChangeKind::Method,
            SymbolKind::Variable => ChangeKind::Variable,
            SymbolKind::Type => ChangeKind::Type,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Changed,
    Removed,
    Added,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ChangeFacet {
    Signature,
    Returns,
    Body,
    Exports,
}

/// What a function returns, when its return statements' syntax makes it obvious (None: unknown, or mixed).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Shape {
    Number,
    Pair,
    Tuple,
    Dict,
    List,
    String,
    Bool,
    None,
}

impl Shape {
    pub fn as_str(self) -> &'static str {
        match self {
            Shape::Number => "number",
            Shape::Pair => "pair",
            Shape::Tuple => "tuple",
            Shape::Dict => "dict",
            Shape::List => "list",
            Shape::String => "string",
            Shape::Bool => "bool",
            Shape::None => "none",
        }
    }
}

pub type ReturnShape = Option<Shape>;

/// The writer's version of a changed definition, as warnings show it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewCode {
    /// The new signature (or definition), normalized.
    pub sig: String,
    /// The new return statements, when they changed (None: unchanged, or none).
    pub returns: Option<String>,
    /// The definition's changed lines, `-old` then `+new` per hunk; None when longer than MAX_DIFF_LINES.
    pub diff: Option<Vec<String>>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Before<T> {
    pub before: T,
    pub after: T,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SymbolChange {
    /// Dotted name (`Cart.total`); `(module)` for top-level code that is not a definition.
    pub qualname: String,
    pub name: String,
    pub kind: ChangeKind,
    pub status: Status,
    pub facets: Vec<ChangeFacet>,
    /// Callers depend on it: a signature, a return value, a removal or rename, an import or export taken away.
    pub contract: bool,
    /// Plain English, e.g. "changed the signature of h0 (added a parameter: y)".
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub advice: Option<String>,
    /// Top-level lines replaced, in the base version (only for `(module)`).
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub lines: Option<Vec<Range>>,
    /// A rename: the new name.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub renamed_to: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub now: Option<NewCode>,
    /// Changed functions: their parameters before and after (None: mascc can't tell).
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub params: Option<Before<Option<Vec<String>>>>,
    /// Changed functions: the shape of what they return before and after.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub shapes: Option<Before<ReturnShape>>,
    /// Changed functions: their declared return types before and after.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub types: Option<Before<Option<String>>>,
}

impl SymbolChange {
    fn simple(qualname: &str, name: &str, kind: ChangeKind, status: Status, facets: Vec<ChangeFacet>, contract: bool, text: String) -> Self {
        SymbolChange {
            qualname: qualname.into(),
            name: name.into(),
            kind,
            status,
            facets,
            contract,
            text,
            advice: None,
            lines: None,
            renamed_to: None,
            now: None,
            params: None,
            shapes: None,
            types: None,
        }
    }
}

/// A diff of a changed definition goes into a warning only up to this many lines.
pub const MAX_DIFF_LINES: usize = 8;

/// The changed lines between two versions of one definition, or None if there are more than `max`.
fn short_diff(before: &str, after: &str, max: usize) -> Option<Vec<String>> {
    let a: Vec<&str> = before.split('\n').collect();
    let b: Vec<&str> = after.split('\n').collect();
    let mut out = Vec::new();
    for h in changed_ranges(before, after) {
        // changed_ranges starts every range at line 1 or later.
        for l in h.old.0..=h.old.1 {
            out.push(format!("-{}", a.get((l - 1) as usize).copied().unwrap_or("")));
        }
        if let Some(n) = h.new {
            for l in n.0..=n.1 {
                out.push(format!("+{}", b.get((l - 1) as usize).copied().unwrap_or("")));
            }
        }
        if out.len() > max {
            return None;
        }
    }
    (!out.is_empty()).then_some(out)
}

fn lines_of(text: &str, r: Range) -> String {
    let v: Vec<&str> = text.split('\n').collect();
    let s = (r[0] - 1).min(v.len());
    let e = r[1].min(v.len()).max(s);
    v[s..e].join("\n")
}

/// How a recipient depends on the changed file.
pub struct Footprint<'a> {
    /// The changed file, and its versions (to map JS/TS exports).
    pub file: &'a str,
    pub def_texts: Vec<Option<&'a str>>,
    /// Qualified names of the symbols it read in the file (None: it read the whole file, or we can't tell which).
    pub reads: Option<HashSet<String>>,
    /// The uses in its own edits (in any file).
    pub refs: &'a NameRefs,
    /// Its own changes to the file (None if it did not write it).
    pub changes: Option<&'a [SymbolChange]>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Reason {
    Reads,
    Calls,
    Both,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Where {
    pub path: String,
    pub range: Option<Range>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Writer {
    pub oid: String,
    pub text: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Verdict {
    pub relevant: bool,
    /// Both: it also changed the symbol; calls: its edits reference it; reads: it read it.
    pub reason: Option<Reason>,
    /// The writer's changes, the ones that matter to the recipient first.
    pub changes: Vec<SymbolChange>,
    /// The change that decided it.
    pub lead: Option<SymbolChange>,
    #[serde(rename = "where")]
    pub where_: Option<Where>,
    /// The writer's version of the file that was judged (judge_pair).
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub writer: Option<Writer>,
}

// ---------------------------------------------------------------- symbols of one version

#[derive(Clone, Debug)]
struct Sym {
    name: String,
    qualname: String,
    kind: ChangeKind,
    range: Range,
    sig: String,
    params: Option<Vec<String>>,
    returns: String,
    return_shape: ReturnShape,
    return_type: Option<String>,
    own: String,
}

const FN: &[&str] = &[
    "function_definition", "lambda", "function_declaration", "generator_function_declaration", "function_expression", "function",
    "arrow_function", "method_definition", "generator_function",
];

struct FnInfo {
    start: usize,
    end: usize,
    idx: usize,
    returns: Vec<String>,
    shapes: Vec<ReturnShape>,
}

struct Extra {
    name: String,
    kind: ChangeKind,
    range: Range,
    sig: String,
}

struct ParsedFile {
    fns: Vec<FnInfo>,
    extra: Vec<Extra>,
}

fn parse_file(root: Node, src: &str, lang: Lang) -> ParsedFile {
    let mut fns: Vec<FnInfo> = Vec::new();
    fn walk(n: Node, owner: Option<usize>, src: &str, fns: &mut Vec<FnInfo>) {
        let mut own = owner;
        if FN.contains(&n.kind()) {
            fns.push(FnInfo { start: line(n), end: end_line(n), idx: n.start_byte(), returns: Vec::new(), shapes: Vec::new() });
            own = Some(fns.len() - 1);
        } else if n.kind() == "return_statement" {
            if let Some(o) = own {
                fns[o].returns.push(norm(text(n, src)));
                fns[o].shapes.push(return_shape(named_children(n).into_iter().next(), src));
            }
        }
        for c in named_children(n) {
            walk(c, own, src, fns);
        }
    }
    walk(root, None, src, &mut fns);
    let mut extra = Vec::new();
    for n in named_children(root) {
        let range = [line(n), end_line(n)];
        let mut add = |name: String, kind: ChangeKind, sig: String| extra.push(Extra { name, kind, range, sig });
        if lang.is_python() && n.kind() == "import_statement" {
            for c in named_children(n) {
                let alias = if c.kind() == "aliased_import" { field(c, "alias").map(|a| text(a, src)) } else { None };
                let dotted = if c.kind() == "aliased_import" { field(c, "name").map(|a| text(a, src)) } else { Some(text(c, src)) };
                if let Some(d) = dotted.filter(|d| !d.is_empty()) {
                    let local = alias.map(str::to_string).unwrap_or_else(|| d.split('.').next().unwrap_or("").to_string());
                    let sig = match alias {
                        Some(a) if !a.is_empty() => format!("import {d} as {a}"),
                        _ => format!("import {d}"),
                    };
                    add(local, ChangeKind::Import, sig);
                }
            }
        } else if lang.is_python() && n.kind() == "import_from_statement" {
            let mod_node = field(n, "module_name");
            let module = mod_node.map(|m| text(m, src)).unwrap_or("");
            let mod_start = mod_node.map(|m| m.start_byte());
            for c in named_children(n) {
                if Some(c.start_byte()) == mod_start {
                    continue;
                }
                if c.kind() == "wildcard_import" {
                    add("*".into(), ChangeKind::Import, format!("from {module} import *"));
                } else if c.kind() == "aliased_import" {
                    let nm = field(c, "name").map(|a| text(a, src)).filter(|s| !s.is_empty());
                    let alias = field(c, "alias").map(|a| text(a, src)).filter(|s| !s.is_empty());
                    if let (Some(nm), Some(alias)) = (nm, alias) {
                        add(alias.into(), ChangeKind::Import, format!("from {module} import {nm}"));
                    }
                } else if c.kind() == "dotted_name" {
                    let t = text(c, src);
                    add(t.into(), ChangeKind::Import, format!("from {module} import {t}"));
                }
            }
        } else if !lang.is_python() && n.kind() == "export_statement" && !named_children(n).iter().any(|c| c.kind().ends_with("declaration")) {
            let source = field(n, "source").map(|s| text(s, src));
            let from = source.map(|s| format!(" from {s}")).unwrap_or_default();
            let kids = named_children(n);
            if let Some(clause) = kids.iter().find(|c| c.kind() == "export_clause") {
                for spec in named_children(*clause).into_iter().filter(|c| c.kind() == "export_specifier") {
                    let nm = field(spec, "name").map(|a| text(a, src)).filter(|s| !s.is_empty());
                    let alias = field(spec, "alias").map(|a| text(a, src)).filter(|s| !s.is_empty());
                    if let Some(nm) = nm {
                        add(alias.unwrap_or(nm).into(), ChangeKind::Export, format!("export {nm}{from}"));
                    }
                }
            } else if source.is_some() {
                let name = kids.iter().find(|c| c.kind() == "namespace_export").map(|c| text(*c, src).to_string()).unwrap_or_else(|| "*".into());
                add(name, ChangeKind::Export, norm(text(n, src)));
            } else if export_default(text(n, src)) {
                add("default".into(), ChangeKind::Export, norm(text(n, src)));
            }
        }
    }
    ParsedFile { fns, extra }
}

/// `/^export\s+default\b/`.
fn export_default(s: &str) -> bool {
    let Some(rest) = s.strip_prefix("export") else { return false };
    let t = rest.trim_start_matches(crate::js::is_space);
    t.len() < rest.len() && t.strip_prefix("default").is_some_and(|r| !r.starts_with(crate::js::is_word))
}

/// Only obvious syntax: a literal, or arithmetic on number literals and plain names (`x + 1`).
fn return_shape(n: Option<Node>, src: &str) -> ReturnShape {
    let Some(n) = n else { return Some(Shape::None) };
    match n.kind() {
        "parenthesized_expression" => return_shape(named_children(n).into_iter().next(), src),
        "tuple" | "expression_list" => Some(if n.named_child_count() == 2 { Shape::Pair } else { Shape::Tuple }),
        "integer" | "float" | "number" => Some(Shape::Number),
        "dictionary" | "object" => Some(Shape::Dict),
        "list" | "array" => Some(Shape::List),
        "string" | "template_string" | "concatenated_string" => Some(Shape::String),
        "true" | "false" => Some(Shape::Bool),
        "none" | "null" | "undefined" => Some(Shape::None),
        _ => (numeric(n, src) == Some(Numeric::Literal)).then_some(Shape::Number),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Numeric {
    Literal,
    Name,
}

/// Arithmetic whose operands are number literals and plain names.
fn numeric(n: Node, src: &str) -> Option<Numeric> {
    match n.kind() {
        "parenthesized_expression" => {
            let k = named_children(n);
            return if k.len() == 1 { numeric(k[0], src) } else { None };
        }
        "integer" | "float" | "number" => return Some(Numeric::Literal),
        "identifier" => return Some(Numeric::Name),
        _ => {}
    }
    let unary = n.kind() == "unary_operator" || n.kind() == "unary_expression";
    let binary = n.kind() == "binary_operator" || n.kind() == "binary_expression";
    if !unary && !binary {
        return None;
    }
    let op = field(n, "operator").map(|o| text(o, src)).unwrap_or("");
    let ok = if unary { op == "-" || op == "+" } else { matches!(op, "+" | "-" | "*" | "/" | "//" | "%" | "**") };
    if !ok {
        return None;
    }
    let parts: Vec<Option<Numeric>> = named_children(n).into_iter().filter(|c| c.kind() != "comment").map(|c| numeric(c, src)).collect();
    if parts.is_empty() || parts.iter().any(Option::is_none) {
        return None;
    }
    Some(if parts.contains(&Some(Numeric::Literal)) { Numeric::Literal } else { Numeric::Name })
}

fn symbols_of(content: &str, lang: Lang) -> Option<Rc<Vec<Sym>>> {
    if !can_parse_source(content, lang) {
        return None;
    }
    memo_symbols(content, lang)
}

fn memo_symbols(content: &str, lang: Lang) -> Option<Rc<Vec<Sym>>> {
    let code = symbols_rc(content, lang);
    let code = code.as_ref().as_ref()?;
    let parsed = memo_parsed("livesymbols", content, lang, |root, src| Some(parse_file(root, src, lang)), || None);
    let parsed = parsed.as_ref().as_ref()?;
    let lines: Vec<&str> = content.split('\n').collect();
    let mut out: Vec<Sym> = code
        .iter()
        .map(|s| {
            let prefix = format!("{}.", s.qualname);
            let members: Vec<&crate::CodeSymbol> = code.iter().filter(|m| m.qualname.starts_with(&prefix)).collect();
            let from = (s.range[0] - 1).min(lines.len());
            let to = s.range[1].min(lines.len()).max(from);
            let own_lines: Vec<&str> = lines[from..to]
                .iter()
                .enumerate()
                .filter(|(i, _)| !members.iter().any(|m| m.range[0] <= s.range[0] + i && s.range[0] + i <= m.range[1]))
                .map(|(_, l)| *l)
                .collect();
            let is_fn = matches!(s.kind, SymbolKind::Function | SymbolKind::Method);
            let f = if is_fn {
                parsed.fns.iter().filter(|f| f.start >= s.range[0] && f.end == s.range[1]).min_by_key(|f| f.idx)
            } else {
                None
            };
            let shape = match f {
                Some(f) if !f.shapes.is_empty() && f.shapes.iter().all(|x| *x == f.shapes[0]) => f.shapes[0],
                _ => None,
            };
            Sym {
                name: s.name.clone(),
                qualname: s.qualname.clone(),
                kind: s.kind.into(),
                range: s.range,
                sig: s.signature_text.clone(),
                params: if is_fn { params_of(&s.signature_text, &s.name) } else { None },
                returns: f.map(|f| f.returns.join("\n")).unwrap_or_default(),
                own: norm(&own_lines.join("\n")),
                return_shape: shape,
                return_type: if is_fn { return_type_of(&s.signature_text) } else { None },
            }
        })
        .collect();
    let mut seen: HashSet<String> = out.iter().map(|s| s.qualname.clone()).collect();
    for e in &parsed.extra {
        // An export list can name a local definition (`export { g }`): its export is a symbol of its own.
        let qualname = if e.kind == ChangeKind::Export { format!("export {}", e.name) } else { e.name.clone() };
        if !seen.insert(qualname.clone()) {
            continue;
        }
        out.push(Sym {
            name: e.name.clone(),
            qualname,
            kind: e.kind,
            range: e.range,
            sig: e.sig.clone(),
            params: None,
            returns: String::new(),
            return_shape: None,
            return_type: None,
            own: e.sig.clone(),
        });
    }
    Some(Rc::new(out))
}

/// What callers of a definition depend on: its signature and its return statements.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Contract {
    pub name: String,
    pub qualname: String,
    pub kind: ChangeKind,
    pub sig: String,
    pub returns: String,
    /// Its lines in the version it came from.
    pub range: Range,
}

/// The definitions of one version of a file, by qualified name (None without a parser).
pub fn contracts(content: &str, lang: Lang) -> Option<IndexMap<String, Contract>> {
    let syms = symbols_of(content, lang)?;
    let mut out = IndexMap::new();
    for s in syms.iter() {
        out.insert(
            s.qualname.clone(),
            Contract { name: s.name.clone(), qualname: s.qualname.clone(), kind: s.kind, sig: s.sig.clone(), returns: s.returns.clone(), range: s.range },
        );
    }
    Some(out)
}

/// The text after the last `)` of a signature (`sig.slice(sig.lastIndexOf(')') + 1)`; all of it without one).
fn after_paren(sig: &str) -> &str {
    match sig.rfind(')') {
        Some(i) => &sig[i + 1..],
        None => sig,
    }
}

/// The declared return type: "def h1(x) -> int" → "int", "function h1(x: number): number" → "number".
fn return_type_of(sig: &str) -> Option<String> {
    let mut t = norm(after_paren(sig));
    // .replace(/\s*(?:\{|:|=>)\s*$/, '')
    for end in ["=>", "{", ":"] {
        if let Some(s) = t.strip_suffix(end) {
            t = s.trim_end_matches(crate::js::is_space).to_string();
            break;
        }
    }
    // .replace(/^(?:->|:)\s*/, '')
    let t = if let Some(s) = t.strip_prefix("->").or_else(|| t.strip_prefix(':')) { s.trim_start_matches(crate::js::is_space).to_string() } else { t };
    let t = crate::js::trim(&t);
    (!t.is_empty()).then(|| t.to_string())
}

/// Parameters, from a signature text: "def h0(x, y=1)" → ["x", "y=1"].
pub(crate) fn params_of(sig: &str, name: &str) -> Option<Vec<String>> {
    let from = sig.find(name).unwrap_or(0);
    let at = sig[from..].find('(')? + from;
    let chars: Vec<char> = sig[at + 1..].chars().collect();
    let prev_char = |i: usize| -> Option<char> { if i == 0 { sig[..at + 1].chars().next_back() } else { Some(chars[i - 1]) } };
    let mut out = Vec::new();
    let mut depth = 0i32;
    let mut cur = String::new();
    for (i, &ch) in chars.iter().enumerate() {
        let arrow = ch == '>' && matches!(prev_char(i), Some('=') | Some('-'));
        if "([{<".contains(ch) {
            depth += 1;
        }
        if ")]}>".contains(ch) && !arrow {
            if depth == 0 {
                let t = crate::js::trim(&cur);
                if !t.is_empty() {
                    out.push(t.to_string());
                }
                return Some(out);
            }
            depth -= 1;
        }
        if ch == ',' && depth == 0 {
            out.push(crate::js::trim(&cur).to_string());
            cur.clear();
        } else {
            cur.push(ch);
        }
    }
    None
}

/// `p.replace(/^[*.\s]+/, '').split(/[\s:=?]/)[0]`.
fn param_name(p: &str) -> String {
    let s = p.trim_start_matches(|c: char| c == '*' || c == '.' || crate::js::is_space(c));
    s.split(|c: char| crate::js::is_space(c) || c == ':' || c == '=' || c == '?').next().unwrap_or("").to_string()
}

fn plural_a(n: usize, w: &str) -> String {
    if n == 1 {
        format!("a {w}")
    } else {
        format!("{n} {w}s")
    }
}

/// How a signature changed, in a few words: "added a parameter: y".
fn how_signature(a: &Sym, b: &Sym) -> String {
    if let (Some(ap), Some(bp)) = (&a.params, &b.params) {
        let before: Vec<String> = ap.iter().map(|p| param_name(p)).collect();
        let after: Vec<String> = bp.iter().map(|p| param_name(p)).collect();
        let added: Vec<&String> = after.iter().filter(|p| !before.contains(p)).collect();
        let removed: Vec<&String> = before.iter().filter(|p| !after.contains(p)).collect();
        let join = |v: &[&String]| v.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(", ");
        if !added.is_empty() && removed.is_empty() {
            return format!("added {}: {}", plural_a(added.len(), "parameter"), join(&added));
        }
        if !removed.is_empty() && added.is_empty() {
            return format!("removed {}: {}", plural_a(removed.len(), "parameter"), join(&removed));
        }
        if ap.join(",") != bp.join(",") {
            return "changed its parameters".into();
        }
        if after_paren(&a.sig) != after_paren(&b.sig) {
            return "changed its return type".into();
        }
    }
    "changed its declaration".into()
}

/// ": `def h0(x)` → `def h0(x, y)`", when both sides are short enough to read.
fn code(before: &str, after: &str) -> String {
    let (b, a) = (norm(before), norm(after));
    if !b.is_empty() && !a.is_empty() && crate::js::utf16_len(&b) <= 80 && crate::js::utf16_len(&a) <= 80 && !b.contains('`') && !a.contains('`') {
        format!(": `{b}` → `{a}`")
    } else {
        String::new()
    }
}

/// `sig.replace(new RegExp(`\\b${name}\\b`), to)`: the first whole-word occurrence.
fn replace_word(sig: &str, name: &str, to: &str) -> String {
    match find_word(sig, name, 0) {
        Some(i) => format!("{}{}{}", &sig[..i], to, &sig[i + name.len()..]),
        None => sig.to_string(),
    }
}

fn parent_of(q: &str) -> &str {
    match q.rfind('.') {
        Some(i) => &q[..i],
        None => "",
    }
}

/// Symbol-level changes from one version of a file to another (None without a parser).
pub fn symbol_diff(before: &str, after: &str, lang: Lang) -> Option<Vec<SymbolChange>> {
    let a = symbols_of(before, lang)?;
    let b = symbols_of(after, lang)?;
    let by_name: HashMap<&str, &Sym> = b.iter().map(|s| (s.qualname.as_str(), s)).collect();
    let old: HashSet<&str> = a.iter().map(|s| s.qualname.as_str()).collect();
    let mut added: Vec<&Sym> = b.iter().filter(|s| !old.contains(s.qualname.as_str())).collect();
    let mut out = Vec::new();
    for s in a.iter() {
        let Some(n) = by_name.get(s.qualname.as_str()) else {
            if s.kind == ChangeKind::Import || s.kind == ChangeKind::Export {
                let text = if s.kind == ChangeKind::Import { format!("removed the import of {}", s.name) } else { format!("stopped exporting {}", s.name) };
                out.push(SymbolChange::simple(&s.qualname, &s.name, s.kind, Status::Removed, vec![ChangeFacet::Exports], true, text));
                continue;
            }
            // A rename: an added symbol of the same kind whose signature is the old one with the new name.
            let to = added
                .iter()
                .position(|x| x.kind == s.kind && parent_of(&x.qualname) == parent_of(&s.qualname) && replace_word(&x.sig, &x.name, &s.name) == s.sig);
            let to = to.map(|i| added.remove(i));
            let text = match to {
                Some(t) => format!("renamed {} to {}", s.qualname, t.name),
                None => format!("removed {}", s.qualname),
            };
            let mut c = SymbolChange::simple(&s.qualname, &s.name, s.kind, Status::Removed, vec![ChangeFacet::Signature], true, text);
            if let Some(t) = to {
                c.renamed_to = Some(t.qualname.clone());
                c.now = Some(NewCode {
                    sig: t.sig.clone(),
                    returns: (t.returns != s.returns && !t.returns.is_empty()).then(|| t.returns.clone()),
                    diff: short_diff(&lines_of(before, s.range), &lines_of(after, t.range), MAX_DIFF_LINES),
                });
            }
            out.push(c);
            continue;
        };
        if s.kind == ChangeKind::Import || s.kind == ChangeKind::Export {
            if n.sig != s.sig {
                let text = if s.kind == ChangeKind::Import { format!("changed the import of {}", s.name) } else { format!("changed the export of {}", s.name) };
                out.push(SymbolChange::simple(&s.qualname, &s.name, s.kind, Status::Changed, vec![ChangeFacet::Exports], true, text));
            }
            continue;
        }
        let sig = n.sig != s.sig;
        let ret = n.returns != s.returns;
        let body = n.own != s.own;
        if !sig && !ret && !body {
            continue;
        }
        let mut facets = Vec::new();
        if sig {
            facets.push(ChangeFacet::Signature);
        }
        if ret {
            facets.push(ChangeFacet::Returns);
        }
        if body && !sig && !ret {
            facets.push(ChangeFacet::Body);
        }
        let q = &s.qualname;
        let what = if s.kind == ChangeKind::Variable || s.kind == ChangeKind::Type {
            format!("changed the definition of {q}{}", code(&s.sig, &n.sig))
        } else if sig && ret {
            format!("changed the signature of {q} ({}){} and what it returns{}", how_signature(s, n), code(&s.sig, &n.sig), code(&s.returns, &n.returns))
        } else if sig {
            format!("changed the signature of {q} ({}){}", how_signature(s, n), code(&s.sig, &n.sig))
        } else if ret {
            format!("changed what {q} returns{}", code(&s.returns, &n.returns))
        } else {
            format!("changed the body of {q}")
        };
        let mut advice: Vec<String> = Vec::new();
        if ret && n.return_shape == Some(Shape::Pair) && s.return_shape.is_some() && s.return_shape != Some(Shape::Pair) {
            let instead = if s.return_shape == Some(Shape::Number) { " instead of a number" } else { "" };
            advice.push(format!("{q} now returns a pair (tuple){instead}; callers that used its value need `[0]` or to unpack it."));
        }
        if sig {
            if let (Some(sp), Some(np)) = (&s.params, &n.params) {
                let old: HashSet<String> = sp.iter().map(|p| param_name(p)).collect();
                let required: Vec<String> = np
                    .iter()
                    .filter(|p| !old.contains(&param_name(p)) && !p.contains('=') && !p.contains('?') && !p.starts_with('*') && !p.starts_with('.'))
                    .map(|p| param_name(p))
                    .collect();
                if !required.is_empty() {
                    advice.push(format!("Callers must pass {}.", required.join(", ")));
                }
            }
        }
        let is_fn = s.kind == ChangeKind::Function || s.kind == ChangeKind::Method;
        let mut c = SymbolChange::simple(
            q,
            &s.name,
            s.kind,
            Status::Changed,
            facets,
            sig || ret || s.kind == ChangeKind::Variable || s.kind == ChangeKind::Type,
            what,
        );
        if !advice.is_empty() {
            c.advice = Some(advice.join(" "));
        }
        if is_fn {
            c.params = Some(Before { before: s.params.clone(), after: n.params.clone() });
            c.shapes = Some(Before { before: s.return_shape, after: n.return_shape });
            c.types = Some(Before { before: s.return_type.clone(), after: n.return_type.clone() });
        }
        c.now = Some(NewCode {
            sig: n.sig.clone(),
            returns: (ret && !n.returns.is_empty()).then(|| n.returns.clone()),
            diff: short_diff(&lines_of(before, s.range), &lines_of(after, n.range), MAX_DIFF_LINES),
        });
        out.push(c);
    }
    for s in added {
        let facet = if s.kind == ChangeKind::Import || s.kind == ChangeKind::Export { ChangeFacet::Exports } else { ChangeFacet::Signature };
        let text = match s.kind {
            ChangeKind::Import => format!("added an import of {}", s.name),
            ChangeKind::Export => format!("started exporting {}", s.name),
            _ => format!("added {}", s.qualname),
        };
        out.push(SymbolChange::simple(&s.qualname, &s.name, s.kind, Status::Added, vec![facet], false, text));
    }
    // Top-level code outside every definition, import and export (blank and comment lines aside).
    let covered = |syms: &[Sym], text: &str, r: Option<Range>| -> bool {
        let Some(r) = r else { return true };
        if r[1] < r[0] {
            return true;
        }
        let ls: Vec<&str> = text.split('\n').collect();
        for l in r[0]..=r[1] {
            let t = crate::js::trim(ls.get(l - 1).copied().unwrap_or(""));
            if t.is_empty() || t.starts_with('#') || t.starts_with("//") {
                continue;
            }
            if !syms.iter().any(|s| s.range[0] <= l && l <= s.range[1]) {
                return false;
            }
        }
        true
    };
    // changed_ranges's ranges start at line 1 or later and end at line 0 or later: they fit a usize Range.
    let lines = |r: (i64, i64)| -> Range { [r.0 as usize, r.1 as usize] };
    let top: Vec<Range> = changed_ranges(before, after)
        .into_iter()
        .filter(|h| !covered(&a, before, Some(lines(h.old))) || !covered(&b, after, h.new.map(lines)))
        .map(|h| lines(h.old))
        .collect();
    if !top.is_empty() {
        let fmt = |r: &Range| {
            if r[1] < r[0] {
                format!("before line {}", r[0])
            } else if r[0] == r[1] {
                format!("line {}", r[0])
            } else {
                format!("lines {}–{}", r[0], r[1])
            }
        };
        let shown: Vec<String> = top.iter().take(3).map(fmt).collect();
        let mut c = SymbolChange::simple(
            "(module)",
            "(module)",
            ChangeKind::Module,
            Status::Changed,
            vec![ChangeFacet::Body],
            false,
            format!("changed top-level code ({})", shown.join(", ")),
        );
        c.lines = Some(top);
        out.push(c);
    }
    Some(out)
}

// ---------------------------------------------------------------- relevance

fn near(a: Range, b: Range) -> bool {
    a[0] <= b[1] + 1 && b[0] <= a[1] + 1
}

/// Does the writer's change matter to the recipient? (See warn.relevance in README.md.)
pub fn judge(changes: &[SymbolChange], r: &Footprint) -> Verdict {
    let rank = |x: Option<Reason>| x.map_or(0, |x| x as u8 + 1);
    let mut scored: Vec<(&SymbolChange, Option<Reason>, Option<Where>)> = Vec::new();
    for c in changes {
        let mut why = None;
        let mut at = None;
        let both = r.changes.is_some_and(|ms| {
            ms.iter().any(|m| {
                if c.kind == ChangeKind::Module {
                    m.kind == ChangeKind::Module
                        && c.lines.as_deref().unwrap_or(&[]).iter().any(|x| m.lines.as_deref().unwrap_or(&[]).iter().any(|y| near(*x, *y)))
                } else {
                    m.qualname == c.qualname
                }
            })
        });
        if both {
            why = Some(Reason::Both);
        } else if c.contract && c.kind != ChangeKind::Module {
            let name = if c.kind == ChangeKind::Import || c.kind == ChangeKind::Export { &c.name } else { &c.qualname };
            let refs: Vec<_> = r.refs.uses(r.file, name, &r.def_texts).into_iter().filter(|u| u.how == Resolution::Yes).collect();
            if let Some(last) = refs.last() {
                why = Some(Reason::Calls);
                let range = match last.write {
                    Some(w) => w,
                    None => Some([last.line, last.line]),
                };
                at = Some(Where { path: last.path.clone(), range });
            } else if r.reads.as_ref().is_none_or(|s| s.contains(&c.qualname)) {
                why = Some(Reason::Reads);
            }
        }
        scored.push((c, why, at));
    }
    let mut lead = None;
    let mut reason: Option<Reason> = None;
    let mut where_ = None;
    for (c, why, at) in &scored {
        if why.is_some() && (reason.is_none() || rank(*why) > rank(reason)) {
            lead = Some((*c).clone());
            reason = *why;
            where_ = at.clone();
        }
    }
    let mut ordered: Vec<&(&SymbolChange, Option<Reason>, Option<Where>)> = scored.iter().collect();
    ordered.sort_by_key(|(_, why, _)| std::cmp::Reverse(rank(*why)));
    Verdict {
        relevant: reason.is_some(),
        reason,
        changes: ordered.into_iter().map(|(c, _, _)| (*c).clone()).collect(),
        lead,
        where_,
        writer: None,
    }
}

// ---------------------------------------------------------------- texts and footprints from the store

/// One side of a pair: an open transaction and the workspace it works in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Party {
    pub txn_id: i64,
    pub workspace: Workspace,
}

/// What `LiveSymbols` reads from the store: mascc-stig-core's `LiveStore` (mascc-stig-store implements it for its SQLite store).
pub use mascc_stig_core::live::{LiveAccess as AccessRow, LiveError, LiveResult, LiveStore, LiveWrite as WriteRow, RowMode};

/// `…[+N chars]` at the end of a truncated input string.
fn truncated(s: &str) -> bool {
    let Some(rest) = s.strip_suffix(" chars]") else { return false };
    let Some(i) = rest.rfind("…[+") else { return false };
    let digits = &rest[i + "…[+".len()..];
    !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
}

fn js_str(v: &Value) -> Option<&str> {
    v.as_str()
}

/// Redo one recorded write of file `rel` on its pre-image: the candidate post-images (the caller checks them by blob
/// id). Claude's file tools (Write, Edit, MultiEdit) and Codex's `apply_patch`; another tool's write (a shell
/// command) can't be redone.
pub fn redo(tool_name: Option<&str>, input_json: Option<&str>, rel: &str, before: &str) -> Vec<String> {
    let Some(input_json) = input_json else { return Vec::new() };
    let Ok(i) = serde_json::from_str::<Value>(input_json) else { return Vec::new() };
    let ok = |v: &Value| js_str(v).filter(|s| !truncated(s)).map(str::to_string);
    if let Some(patch) = mascc_stig_core::patch::patch_text(&i).or_else(|| i["input"].as_str().filter(|p| p.contains("*** Begin Patch")).map(str::to_string)) {
        return apply_patch_to(&patch, rel, before, false).into_iter().collect();
    }
    match tool_name {
        Some("Write") => ok(&i["content"]).into_iter().collect(),
        Some("Edit") => {
            let (Some(old), Some(new)) = (ok(&i["old_string"]), ok(&i["new_string"])) else { return Vec::new() };
            if old.is_empty() {
                return Vec::new();
            }
            if i["replace_all"] == Value::Bool(true) {
                return vec![crate::js::split_join(before, &old, &new)];
            }
            let mut out = Vec::new();
            let mut from = 0;
            while let Some(k) = before.get(from..).and_then(|s| s.find(&old)) {
                let at = from + k;
                out.push(format!("{}{}{}", &before[..at], new, &before[at + old.len()..]));
                if out.len() >= 20 {
                    break;
                }
                from = at + before[at..].chars().next().map_or(1, char::len_utf8);
            }
            out
        }
        Some("MultiEdit") => {
            let Some(edits) = i["edits"].as_array() else { return Vec::new() };
            let mut cur = before.to_string();
            for e in edits {
                let (Some(old), Some(new)) = (ok(&e["old_string"]), ok(&e["new_string"])) else { return Vec::new() };
                if old.is_empty() || !cur.contains(&old) {
                    return Vec::new();
                }
                cur = if e["replace_all"] == Value::Bool(true) { crate::js::split_join(&cur, &old, &new) } else { cur.replacen(&old, &new, 1) };
            }
            vec![cur]
        }
        _ => Vec::new(),
    }
}

/// Apply the part of an `apply_patch` envelope that updates or adds `rel` (the envelope may name it by an absolute
/// path) to its text `text`; `reverse`: undo it on its post-image. None when it doesn't touch `rel`, moves or deletes
/// it, or a hunk's lines aren't there.
fn apply_patch_to(patch: &str, rel: &str, text: &str, reverse: bool) -> Option<String> {
    let names = |p: &str| p == rel || p.ends_with(&format!("/{rel}"));
    let (mut found, mut add) = (false, false);
    let mut hunks: Vec<(Vec<&str>, Vec<&str>)> = Vec::new();
    for raw in patch.split('\n') {
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        let header = [("*** Update File: ", false), ("*** Add File: ", true), ("*** Delete File: ", false)].into_iter().find_map(|(tag, a)| Some((line.strip_prefix(tag)?.trim(), a, tag)));
        if let Some((path, a, tag)) = header {
            if found {
                break;
            }
            if names(path) {
                if tag.starts_with("*** Delete") {
                    return None;
                }
                (found, add) = (true, a);
                hunks.push((Vec::new(), Vec::new()));
            }
            continue;
        }
        if !found {
            continue;
        }
        if line.starts_with("*** Move to: ") {
            return None;
        }
        if line.starts_with("*** ") {
            continue;
        }
        if line.starts_with("@@") {
            hunks.push((Vec::new(), Vec::new()));
            continue;
        }
        let h = hunks.last_mut()?;
        let (removed, added) = if reverse { ('+', '-') } else { ('-', '+') };
        match line.chars().next() {
            Some(c) if c == added => h.1.push(&line[1..]),
            Some(c) if c == removed => h.0.push(&line[1..]),
            Some(' ') => {
                h.0.push(&line[1..]);
                h.1.push(&line[1..]);
            }
            None => {
                h.0.push("");
                h.1.push("");
            }
            _ => return None,
        }
    }
    if !found {
        return None;
    }
    if add {
        if reverse {
            return None;
        }
        let lines: Vec<&str> = hunks.into_iter().flat_map(|h| h.1).collect();
        return Some(format!("{}\n", lines.join("\n")));
    }
    let mut cur: Vec<String> = text.split('\n').map(str::to_string).collect();
    let mut at = 0;
    for (old, new) in hunks.into_iter().filter(|h| !(h.0.is_empty() && h.1.is_empty())) {
        if old.is_empty() {
            return None;
        }
        let k = (at..=cur.len().saturating_sub(old.len())).find(|&k| cur.len() >= k + old.len() && cur[k..k + old.len()].iter().zip(&old).all(|(a, b)| a == b))?;
        cur.splice(k..k + old.len(), new.iter().map(|l| l.to_string()));
        at = k + new.len();
    }
    Some(cur.join("\n"))
}

/// Undo one recorded write on its post-image: the candidate pre-images (the caller checks them by blob id).
/// Claude's Edit and MultiEdit, and Codex's `apply_patch` of file `rel` (whose envelope names its files).
pub fn undo(tool_name: Option<&str>, input_json: Option<&str>, rel: Option<&str>, after: &str) -> Vec<String> {
    let Some(input_json) = input_json else { return Vec::new() };
    let Ok(i) = serde_json::from_str::<Value>(input_json) else { return Vec::new() };
    if let Some(rel) = rel {
        if let Some(patch) = mascc_stig_core::patch::patch_text(&i).or_else(|| i["input"].as_str().filter(|p| p.contains("*** Begin Patch")).map(str::to_string)) {
            return apply_patch_to(&patch, rel, after, true).into_iter().collect();
        }
    }
    let ok = |v: &Value| js_str(v).filter(|s| !truncated(s)).map(str::to_string);
    if tool_name == Some("Edit") {
        if let (Some(old), Some(new)) = (ok(&i["old_string"]), ok(&i["new_string"])) {
            if !new.is_empty() {
                if i["replace_all"] == Value::Bool(true) {
                    return vec![crate::js::split_join(after, &new, &old)];
                }
                let mut out = Vec::new();
                let mut from = 0;
                while let Some(k) = after.get(from..).and_then(|s| s.find(&new)) {
                    let at = from + k;
                    out.push(format!("{}{}{}", &after[..at], old, &after[at + new.len()..]));
                    if out.len() >= 20 {
                        break;
                    }
                    from = at + after[at..].chars().next().map_or(1, char::len_utf8);
                }
                return out;
            }
        }
    }
    if tool_name == Some("MultiEdit") {
        if let Some(edits) = i["edits"].as_array() {
            let mut cur = after.to_string();
            for e in edits.iter().rev() {
                let (Some(old), Some(new)) = (ok(&e["old_string"]), ok(&e["new_string"])) else { return Vec::new() };
                if new.is_empty() {
                    return Vec::new();
                }
                cur = if e["replace_all"] == Value::Bool(true) {
                    crate::js::split_join(&cur, &new, &old)
                } else if cur.contains(&new) {
                    cur.replacen(&new, &old, 1)
                } else {
                    cur
                };
            }
            return vec![cur];
        }
    }
    Vec::new()
}

/// The text a write put in, from its input, for the names it references (None: use the file).
pub fn inserted_text(tool_name: Option<&str>, input_json: Option<&str>) -> Option<String> {
    let i: Value = serde_json::from_str(input_json?).ok()?;
    if !i.is_object() {
        return None;
    }
    match tool_name {
        Some("Edit") if i["new_string"].is_string() => return i["new_string"].as_str().map(str::to_string),
        Some("Write") if i["content"].is_string() => return i["content"].as_str().map(str::to_string),
        Some("MultiEdit") if i["edits"].is_array() => {
            // `e.new_string` of a null element throws in the TypeScript build: the input counts as unreadable.
            if i["edits"].as_array().unwrap().iter().any(Value::is_null) {
                return None;
            }
            let parts: Vec<String> = i["edits"].as_array().unwrap().iter().map(|e| e.get("new_string").filter(|v| !v.is_null()).map(crate::js::to_js_string).unwrap_or_default()).collect();
            return Some(parts.join("\n"));
        }
        _ => {}
    }
    let patch = i["input"].as_str().or_else(|| i["command"].as_str());
    if tool_name == Some("apply_patch") {
        if let Some(p) = patch.filter(|p| !p.is_empty()) {
            let lines: Vec<&str> = p.split('\n').filter(|l| l.starts_with('+') && !l.starts_with("+++")).map(|l| &l[1..]).collect();
            return Some(lines.join("\n"));
        }
    }
    None
}

const MAX_FILE_BYTES: usize = MAX_SYMBOL_SOURCE_BYTES;

#[derive(Clone)]
struct Disk {
    text: String,
    oid: String,
}

/// The base text of a party's change, its current copy and the symbol changes between them.
pub struct PartyChange {
    pub base: String,
    pub now_text: String,
    pub now_oid: String,
    pub changes: Vec<SymbolChange>,
}

/// A party's change to a text file: the version its first access saw (`base`) and its copy now.
#[derive(Debug, Clone)]
pub struct TextChange {
    pub base_oid: String,
    pub base: String,
    pub now_oid: String,
    pub now: String,
}

/// File texts and workspace copies one `LiveSymbols` has seen.
#[derive(Default)]
struct Texts {
    /// File texts by blob id.
    texts: HashMap<String, String>,
    /// Workspace copies by (workspace id, path) (None: missing, or too large).
    disks: HashMap<(String, String), Option<Disk>>,
    /// Each workspace's content, through its kind, by workspace id (None: its files can't be read).
    sources: HashMap<String, Option<Box<dyn Content>>>,
    /// The workspace whose own process this is (read from its directory: mascc-stig-git `kinds::own_content`).
    own: Option<String>,
}

impl Texts {
    /// A transaction's copy of a file, read through its workspace's kind (mascc-stig-git `kinds::content`).
    fn disk(&mut self, p: &Party, rel: &str) -> Option<Disk> {
        let key = (p.workspace.id.clone(), rel.to_string());
        if let Some(v) = self.disks.get(&key) {
            return v.clone();
        }
        let own = self.own.as_deref() == Some(p.workspace.id.as_str());
        let src = self.sources.entry(p.workspace.id.clone()).or_insert_with(|| if own { mascc_stig_git::kinds::own_content(&p.workspace) } else { mascc_stig_git::kinds::content(&p.workspace) });
        let v = src
            .as_deref()
            .and_then(|s| s.read(rel).ok().flatten())
            .filter(|b| b.len() <= MAX_FILE_BYTES)
            .map(|buf| Disk { oid: blob_oid(&buf), text: String::from_utf8_lossy(&buf).into_owned() });
        if let Some(d) = &v {
            self.texts.insert(d.oid.clone(), d.text.clone());
        }
        self.disks.insert(key, v.clone());
        v
    }
}

/// Symbol analysis for one hook call: caches file texts by blob id, per-file symbol diffs and per-transaction
/// footprints, so a call that meets several peers parses each version once.
pub struct LiveSymbols<'s> {
    store: &'s dyn LiveStore,
    cache: Rc<std::cell::RefCell<Texts>>,
    rebuilt: HashSet<(i64, i64)>,
    refs_by_txn: HashMap<i64, Rc<NameRefs>>,
    diffs: HashMap<(String, String), Option<Vec<SymbolChange>>>,
}

impl<'s> LiveSymbols<'s> {
    /// `texts`: file versions the caller already has (an SDK observation's content).
    pub fn new(store: &'s dyn LiveStore, texts: impl IntoIterator<Item = String>) -> Self {
        let mut t = HashMap::new();
        for x in texts {
            t.insert(blob_oid(x.as_bytes()), x);
        }
        LiveSymbols {
            store,
            cache: Rc::new(std::cell::RefCell::new(Texts { texts: t, ..Texts::default() })),
            rebuilt: HashSet::new(),
            refs_by_txn: HashMap::new(),
            diffs: HashMap::new(),
        }
    }

    /// This is the own process of workspace `ws` (the hook in it, a `Work` that records its files): its copy of a
    /// file is read from its directory, as its accesses were recorded, not from what it last published.
    pub fn own(self, ws: Option<&Workspace>) -> Self {
        self.cache.borrow_mut().own = ws.map(|w| w.id.clone());
        self
    }

    /// A party's copy of a file as of its last recorded write to it (`rows`: its accesses to the file). A copy that
    /// lags it (a clone's published state, up to the publish interval behind) is brought up to it by redoing the
    /// recorded writes after it. Outer None: it did not write the file. Inner None: its copy is missing, or changed
    /// outside its recorded writes.
    fn current(&mut self, p: &Party, rel: &str, rows: &[AccessRow]) -> Option<Option<Disk>> {
        let last = rows.iter().rfind(|a| a.mode == RowMode::Write)?.version_after.clone();
        let Some(mut cur) = self.disk(p, rel) else { return Some(None) };
        if last.as_deref() == Some(cur.oid.as_str()) {
            return Some(Some(cur));
        }
        for wr in rows.iter().filter(|a| a.mode == RowMode::Write) {
            if last.as_deref() == Some(cur.oid.as_str()) {
                break;
            }
            let (Some(vb), Some(va)) = (wr.version_before.as_deref(), wr.version_after.as_deref()) else { continue };
            if vb != cur.oid {
                continue;
            }
            let next = self.known(va).or_else(|| redo(wr.tool_name.as_deref(), wr.input_json.as_deref(), rel, &cur.text).into_iter().find(|t| blob_oid(t.as_bytes()) == va));
            let Some(next) = next else { break };
            self.remember(va, next.clone());
            cur = Disk { text: next, oid: va.to_string() };
        }
        Some((last.as_deref() == Some(cur.oid.as_str())).then_some(cur))
    }

    /// Symbols are usable for this file (a parser is loaded for its language).
    pub fn usable(rel: &str) -> bool {
        lang_for(rel).is_some()
    }

    fn disk(&mut self, p: &Party, rel: &str) -> Option<Disk> {
        self.cache.borrow_mut().disk(p, rel)
    }

    fn known(&self, oid: &str) -> Option<String> {
        self.cache.borrow().texts.get(oid).cloned()
    }

    fn remember(&self, oid: &str, text: String) {
        self.cache.borrow_mut().texts.insert(oid.to_string(), text);
    }

    /// The text of one version of a file: from a workspace copy that still has it, or by undoing recorded edits.
    fn text(&mut self, oid: &str, resource_id: i64, rel: &str) -> LiveResult<Option<String>> {
        if let Some(t) = self.known(oid) {
            return Ok(Some(t));
        }
        for (txn_id, workspace) in self.store.recent_workspaces()? {
            if self.disk(&Party { txn_id, workspace }, rel).is_some_and(|d| d.oid == oid) {
                return Ok(self.known(oid));
            }
        }
        for (txn, root) in self.store.open_writers(resource_id)? {
            if !self.rebuilt.insert((txn, resource_id)) {
                continue;
            }
            let writes: Vec<AccessRow> = self.store.accesses(txn, resource_id)?.into_iter().filter(|a| a.mode == RowMode::Write).collect();
            let mut cur = self.disk(&Party { txn_id: txn, workspace: root }, rel);
            for wr in writes.iter().rev() {
                let Some(c) = cur.as_ref() else { break };
                let Some(vb) = wr.version_before.as_deref() else { break };
                if wr.version_after.as_deref() != Some(c.oid.as_str()) {
                    break;
                }
                let prev = self.known(vb).or_else(|| {
                    undo(wr.tool_name.as_deref(), wr.input_json.as_deref(), Some(rel), &c.text).into_iter().find(|t| blob_oid(t.as_bytes()) == vb)
                });
                let Some(prev) = prev else { break };
                self.remember(vb, prev.clone());
                cur = Some(Disk { text: prev, oid: vb.to_string() });
            }
            if let Some(t) = self.known(oid) {
                return Ok(Some(t));
            }
        }
        Ok(None)
    }

    fn diff(&mut self, base_oid: &str, base: &str, now: &Disk, lang: Lang) -> Option<Vec<SymbolChange>> {
        let key = (base_oid.to_string(), now.oid.clone());
        if let Some(d) = self.diffs.get(&key) {
            return d.clone();
        }
        let d = symbol_diff(base, &now.text, lang);
        self.diffs.insert(key, d.clone());
        d
    }

    /// The uses in a transaction's edits, in every file it wrote, with where.
    fn refs(&mut self, p: &Party) -> LiveResult<Rc<NameRefs>> {
        if let Some(h) = self.refs_by_txn.get(&p.txn_id) {
            return Ok(h.clone());
        }
        let party = p.clone();
        let cache = self.cache.clone();
        let reader: crate::references::Reader = Box::new(move |rel: &str| cache.borrow_mut().disk(&party, rel).map(|d| d.text));
        let mut out = NameRefs::new(Some(reader));
        for w in self.store.file_writes(p.txn_id)? {
            if lang_for(&w.path).is_none() {
                continue;
            }
            let range = match (w.line_start, w.line_end) {
                (Some(s), Some(e)) if e >= s => Some([s, e]),
                _ => None,
            };
            let ft = self.disk(p, &w.path).map(|d| d.text);
            let ins = inserted_text(w.tool_name.as_deref(), w.input_json.as_deref());
            out.add_write(&w.path, ft.as_deref(), ins.as_deref(), range, None);
        }
        let out = Rc::new(out);
        self.refs_by_txn.insert(p.txn_id, out.clone());
        Ok(out)
    }

    /// The version of a file a party's first access to it saw, when mascc can find its text.
    pub fn base_of(&mut self, p: &Party, rel: &str) -> LiveResult<Option<String>> {
        let Some(res) = self.store.file_resource(rel)? else { return Ok(None) };
        let Some(base) = self.store.accesses(p.txn_id, res)?.into_iter().find_map(|a| a.version_before) else { return Ok(None) };
        self.text(&base, res, rel)
    }

    /// A transaction's copy of a file (None: missing, or too large).
    pub fn file_text(&mut self, p: &Party, rel: &str) -> Option<String> {
        self.disk(p, rel).map(|d| d.text)
    }

    /// A party's uncommitted change to a file, by symbols: from the version its first access saw to its copy now.
    pub fn change_of(&mut self, resource_id: i64, rel: &str, p: &Party) -> LiveResult<Option<PartyChange>> {
        let Some(lang) = lang_for(rel) else { return Ok(None) };
        let rows = self.store.accesses(p.txn_id, resource_id)?;
        let Some(base) = rows.iter().find_map(|a| a.version_before.clone()) else { return Ok(None) };
        let Some(Some(d)) = self.current(p, rel, &rows) else { return Ok(None) };
        let Some(base_text) = self.text(&base, resource_id, rel)? else { return Ok(None) };
        let Some(changes) = self.diff(&base, &base_text, &d, lang) else { return Ok(None) };
        Ok(Some(PartyChange { base: base_text, now_text: d.text, now_oid: d.oid, changes }))
    }

    /// A party's uncommitted change to any text file, without a parser: the version its first access to it saw, and
    /// its copy as of its last recorded write (None: it did not write the file, a text is missing, or one is not
    /// text).
    pub fn text_change(&mut self, resource_id: i64, rel: &str, p: &Party) -> LiveResult<Option<TextChange>> {
        let rows = self.store.accesses(p.txn_id, resource_id)?;
        let Some(base) = rows.iter().find_map(|a| a.version_before.clone()) else { return Ok(None) };
        let Some(Some(d)) = self.current(p, rel, &rows) else { return Ok(None) };
        let Some(base_text) = self.text(&base, resource_id, rel)? else { return Ok(None) };
        if d.text.contains('\0') || base_text.contains('\0') {
            return Ok(None);
        }
        Ok(Some(TextChange { base_oid: base, base: base_text, now_oid: d.oid, now: d.text }))
    }

    /// The text of one version (blob id) of a file, when mascc can find it.
    pub fn version_text(&mut self, oid: &str, resource_id: i64, rel: &str) -> LiveResult<Option<String>> {
        self.text(oid, resource_id, rel)
    }

    /// The store it reads.
    pub fn store(&self) -> &'s dyn LiveStore {
        self.store
    }

    /// Judge the writer's uncommitted changes to a file for the recipient, by symbols. None when that isn't possible
    /// (the two didn't start from the same version, or a text is missing): the caller uses lines.
    pub fn judge_pair(&mut self, resource_id: i64, rel: &str, writer: &Party, recipient: &Party) -> LiveResult<Option<Verdict>> {
        let Some(lang) = lang_for(rel) else { return Ok(None) };
        let w = self.store.accesses(writer.txn_id, resource_id)?;
        let r = self.store.accesses(recipient.txn_id, resource_id)?;
        self.judge_rows(resource_id, rel, lang, writer, recipient, &w, &r)
    }

    #[allow(clippy::too_many_arguments)]
    fn judge_rows(&mut self, resource_id: i64, rel: &str, lang: Lang, writer: &Party, recipient: &Party, w: &[AccessRow], r: &[AccessRow]) -> LiveResult<Option<Verdict>> {
        macro_rules! some {
            ($e:expr) => {
                match $e {
                    Some(x) => x,
                    None => return Ok(None),
                }
            };
        }
        let base_of = |rows: &[AccessRow]| rows.iter().find_map(|a| a.version_before.clone());
        let base = some!(base_of(w));
        if Some(&base) != base_of(r).as_ref() {
            return Ok(None);
        }
        // Outer None: did not write. Inner None: changed outside its recorded writes.
        let w_now = some!(some!(self.current(writer, rel, w)));
        let r_now = self.current(recipient, rel, r);
        if matches!(r_now, Some(None)) {
            return Ok(None);
        }
        let r_now = r_now.flatten();
        let base_text = some!(self.text(&base, resource_id, rel)?);
        let changes = some!(self.diff(&base, &base_text, &w_now, lang));
        let r_changes = match &r_now {
            Some(rn) => Some(some!(self.diff(&base, &base_text, rn, lang))),
            None => None,
        };
        let mut reads: Option<HashSet<String>> = Some(HashSet::new());
        for a in r.iter().filter(|x| x.mode == RowMode::Read) {
            let (Some(s), Some(e), Some(vb)) = (a.line_start, a.line_end, a.version_before.as_deref()) else {
                reads = None;
                break;
            };
            let t = self.text(vb, resource_id, rel)?;
            let syms = t.as_deref().and_then(|t| symbols_of(t, lang));
            let Some(syms) = syms else {
                reads = None;
                break;
            };
            if let Some(set) = reads.as_mut() {
                for sym in syms.iter() {
                    if sym.range[0] <= e && s <= sym.range[1] {
                        set.insert(sym.qualname.clone());
                    }
                }
            }
        }
        let refs = self.refs(recipient)?;
        let fp = Footprint {
            file: rel,
            def_texts: vec![Some(base_text.as_str()), Some(w_now.text.as_str())],
            reads,
            refs: &refs,
            changes: r_changes.as_deref(),
        };
        let mut v = judge(&changes, &fp);
        v.writer = Some(Writer { oid: w_now.oid.clone(), text: w_now.text.clone() });
        Ok(Some(v))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_recorded_write_is_redone_on_its_pre_image() {
        let before = "def f(x):\n    return x\n\n\ndef g(x):\n    return x\n";
        let edit = r#"{"file_path": "/c/pkg/m.py", "old_string": "def g(x):\n    return x", "new_string": "def g(x, y):\n    return x + y"}"#;
        let after = "def f(x):\n    return x\n\n\ndef g(x, y):\n    return x + y\n";
        assert_eq!(redo(Some("Edit"), Some(edit), "pkg/m.py", before), vec![after.to_string()]);
        // Undo is its inverse.
        assert!(undo(Some("Edit"), Some(edit), None, after).contains(&before.to_string()));
        assert_eq!(redo(Some("Write"), Some(r#"{"file_path": "/c/pkg/m.py", "content": "X = 1\n"}"#), "pkg/m.py", before), vec!["X = 1\n".to_string()]);
        let multi = r#"{"edits": [{"old_string": "def f(x)", "new_string": "def f(x, z)"}, {"old_string": "def g(x)", "new_string": "def g(y)"}]}"#;
        assert_eq!(redo(Some("MultiEdit"), Some(multi), "pkg/m.py", before), vec![before.replace("def f(x)", "def f(x, z)").replace("def g(x)", "def g(y)")]);
        assert!(redo(Some("Edit"), Some(r#"{"old_string": "absent", "new_string": "x"}"#), "pkg/m.py", before).is_empty());
        assert!(redo(Some("Bash"), Some(r#"{"command": "sed -i s/x/y/ pkg/m.py"}"#), "pkg/m.py", before).is_empty());
        // Codex's apply_patch: the section of the file, its hunks in order; another file's section is not applied.
        let patch = "*** Begin Patch\n*** Update File: /c/pkg/other.py\n@@\n-A\n+B\n*** Update File: /c/pkg/m.py\n@@\n def f(x):\n-    return x\n+    return x * 2\n@@ def g\n-def g(x):\n+def g(x, y):\n*** End Patch";
        let input = serde_json::json!({ "command": patch }).to_string();
        let patched = "def f(x):\n    return x * 2\n\n\ndef g(x, y):\n    return x\n";
        assert_eq!(redo(Some("apply_patch"), Some(&input), "pkg/m.py", before), vec![patched.to_string()]);
        assert_eq!(undo(Some("apply_patch"), Some(&input), Some("pkg/m.py"), patched), vec![before.to_string()]);
        let add = serde_json::json!({ "input": "*** Begin Patch\n*** Add File: pkg/new.py\n+N = 1\n+M = 2\n*** End Patch" }).to_string();
        assert_eq!(redo(Some("apply_patch"), Some(&add), "pkg/new.py", ""), vec!["N = 1\nM = 2\n".to_string()]);
        let moved = serde_json::json!({ "command": "*** Begin Patch\n*** Update File: pkg/m.py\n*** Move to: pkg/n.py\n@@\n-def f(x):\n+def f(y):\n*** End Patch" }).to_string();
        assert!(redo(Some("apply_patch"), Some(&moved), "pkg/m.py", before).is_empty());
    }

    #[test]
    fn signature_pieces() {
        assert_eq!(params_of("def h0(x, y=1)", "h0"), Some(vec!["x".into(), "y=1".into()]));
        assert_eq!(params_of("export function f(a: Map<string, number>, cb: () => void): void", "f"), Some(vec!["a: Map<string, number>".into(), "cb: () => void".into()]));
        assert_eq!(params_of("const X = 1", "X"), None);
        assert_eq!(return_type_of("def h1(x) -> int"), Some("int".into()));
        assert_eq!(return_type_of("export function h1(x: number): number"), Some("number".into()));
        assert_eq!(return_type_of("def h1(x)"), None);
        assert_eq!(param_name("**kw: Any"), "kw");
        assert_eq!(param_name("...rest: T[]"), "rest");
        assert!(truncated("abc…[+12 chars]"));
        assert!(!truncated("abc…[+ chars]"));
    }

    #[test]
    fn a_comment_in_a_multi_line_signature_is_not_a_parameter() {
        let sig = |src: &str, lang: Lang| crate::symbols::extract_symbols(src, lang).into_iter().find(|s| s.name == "f").map(|s| params_of(&s.signature_text, "f"));
        let py = "def f(filter=None, *, channels=(),  # noqa: A002\n      threads=(), since=None):\n    return 1\n";
        assert_eq!(sig(py, Lang::Python), Some(Some(vec!["filter=None".into(), "*".into(), "channels=()".into(), "threads=()".into(), "since=None".into()])));
        let ts = "export function f(a: number, // the first, (an aside)\n  b: string /* why */, c?: number): void {\n  return;\n}\n";
        assert_eq!(sig(ts, Lang::Typescript), Some(Some(vec!["a: number".into(), "b: string".into(), "c?: number".into()])));
        let js = "export const f = (a, // note\n  b) => {\n  return a;\n};\n";
        assert_eq!(sig(js, Lang::Javascript), Some(Some(vec!["a".into(), "b".into()])));
    }
}
