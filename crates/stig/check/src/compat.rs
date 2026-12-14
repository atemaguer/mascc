//! Compatibility of a definition's change with one use of it: the judgement the read-version rule
//! (resting), dirty reads (`uses_peer_form`, mascc-stig-lang's callers), write skew's incoming direction (symbolic) and
//! sync's "your code still uses the old version" share.
//!
//! A use is a line that uses a definition, already resolved to it. `from` is the version of the defining file the use
//! was written against, `to` the one it will run against. By kind of definition:
//! - comments and whitespace never count;
//! - interfaces, object types, classes (TS) and classes / dataclasses (Python), as members: an added optional field is
//!   compatible with every use; an added required field breaks only constructions that lack it; a removed field, or one
//!   whose type changed, breaks only uses that access it and constructions that set it. An import, or the name as a
//!   type alone, never breaks;
//! - a constant whose value is an object literal (a Python dict literal), as members: its keys, all required, a value
//!   compared by its text;
//! - type aliases of unions, and enums: an added member is compatible unless the line switches over it; a removed
//!   member breaks a line that names it;
//! - other type aliases, and a changed `extends` or type parameters: mascc can't tell (may be affected);
//! - functions: the parameter and return judgement of `uses_peer_form`;
//! - anything else: unjudged, the caller keeps its own rule.
//!
//! No git and no store: it runs in the hook and in the landing check.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::OnceLock;

use indexmap::{IndexMap, IndexSet};
use mascc_stig_lang::callers::{accepts, callee_changes, change_words, uses_peer_form as lang_uses_peer_form, TypeUseVerdict, WorkLines};
use mascc_stig_lang::js::{is_ident, norm, slice_utf16_prefix, utf16_len};
use mascc_stig_lang::livesymbols::symbol_diff;
use mascc_stig_lang::parse::{in_parse_scope, lang_for, memo_parsed, with_parsed_source, Lang};
use mascc_stig_lang::symbols::extract_symbols;
use regex::Regex;
use tree_sitter::Node;

/// A line that uses a definition, as the resolver found it. `local`: the name it has there (an import alias), default
/// the definition's.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedUse {
    pub path: String,
    pub content: String,
    /// 1-based.
    pub line: usize,
    pub local: Option<String>,
}

impl ResolvedUse {
    pub fn new(path: &str, content: &str, line: usize) -> ResolvedUse {
        ResolvedUse { path: path.into(), content: content.into(), line, local: None }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    Compatible,
    Breaks,
    Unknown,
}

impl Verdict {
    pub fn as_str(self) -> &'static str {
        match self {
            Verdict::Compatible => "compatible",
            Verdict::Breaks => "breaks",
            Verdict::Unknown => "unknown",
        }
    }
}

/// members: interface, object type, class, object-literal constant; union: union alias or enum; alias: another type
/// alias; other: unjudged.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DefKind {
    Members,
    Union,
    Alias,
    Function,
    Other,
}

impl DefKind {
    pub fn as_str(self) -> &'static str {
        match self {
            DefKind::Members => "members",
            DefKind::Union => "union",
            DefKind::Alias => "alias",
            DefKind::Function => "function",
            DefKind::Other => "other",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UseJudgement {
    pub verdict: Verdict,
    pub kind: DefKind,
    /// The change, without the definition: "`Finding` gained optional fields `direction`, `level`".
    pub change: String,
    /// What the line does with it: "uses `Finding` as a type only", "reads `f.callers`". Empty when unjudged.
    pub use_: String,
    /// A short diff of the definition (`-old`, `+new` lines); None when none or too long.
    pub diff: Option<Vec<String>>,
    /// Only comments or whitespace changed.
    pub cosmetic: bool,
}

/// The severity of a judgement's report (src/compat.ts severityOf).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JudgedSeverity {
    High,
    Medium,
}

impl JudgedSeverity {
    pub fn as_str(self) -> &'static str {
        match self {
            JudgedSeverity::High => "high",
            JudgedSeverity::Medium => "medium",
        }
    }
    pub fn severity(self) -> mascc_stig_core::Severity {
        match self {
            JudgedSeverity::High => mascc_stig_core::Severity::High,
            JudgedSeverity::Medium => mascc_stig_core::Severity::Medium,
        }
    }
}

/// How a judgement reports: None (compatible: not reported), High (breaks; or mascc can't tell for a function or an
/// unjudged definition, which keeps the rule's own judgement), Medium (a type mascc can't settle: may be affected).
pub fn severity_of(j: &UseJudgement) -> Option<JudgedSeverity> {
    match j.verdict {
        Verdict::Compatible => None,
        Verdict::Breaks => Some(JudgedSeverity::High),
        Verdict::Unknown if matches!(j.kind, DefKind::Function | DefKind::Other) => Some(JudgedSeverity::High),
        Verdict::Unknown => Some(JudgedSeverity::Medium),
    }
}

// ---------------------------------------------------------------- definitions

#[derive(Clone, Debug)]
struct Member {
    name: String,
    optional: bool,
    ty: String,
}

#[derive(Clone, Debug)]
struct Def {
    kind: DefKind,
    /// The definition's tokens without comments: equal tokens are the same definition.
    tokens: String,
    /// The definition's text, for the short diff.
    text: String,
    /// members: what isn't a member (extends, type parameters, bases, decorators).
    header: Option<String>,
    members: Option<IndexMap<String, Member>>,
    /// Constructor parameters; None: none declared, or not a class.
    ctor: Option<Vec<String>>,
    /// union: member key → its text.
    union: Option<IndexMap<String, String>>,
    enum_like: bool,
    /// members: a constant whose value is an object literal.
    value_object: bool,
}

impl Def {
    fn plain(kind: DefKind, tokens: String, text: String) -> Def {
        Def { kind, tokens, text, header: None, members: None, ctor: None, union: None, enum_like: false, value_object: false }
    }
}

const MAX_DIFF: usize = 8;

/// Node helpers over one source text.
#[derive(Clone, Copy)]
struct Src<'s>(&'s str);

impl<'s> Src<'s> {
    fn text(self, n: Node) -> &'s str {
        &self.0[n.start_byte()..n.end_byte()]
    }
}

fn named<'t>(n: Node<'t>) -> Vec<Node<'t>> {
    let mut c = n.walk();
    n.named_children(&mut c).collect()
}

fn kids<'t>(n: Node<'t>) -> Vec<Node<'t>> {
    let mut c = n.walk();
    n.children(&mut c).collect()
}

fn field<'t>(n: Node<'t>, name: &str) -> Option<Node<'t>> {
    n.child_by_field_name(name)
}

fn same(a: Node, b: Node) -> bool {
    a.start_byte() == b.start_byte() && a.end_byte() == b.end_byte() && a.kind() == b.kind()
}

fn tokens_of(s: Src, n: Node, skip: Option<Node>) -> String {
    fn walk(s: Src, x: Node, skip: Option<Node>, out: &mut Vec<String>) {
        if x.kind() == "comment" || skip.is_some_and(|k| same(x, k)) {
            return;
        }
        if x.child_count() == 0 {
            let t = s.text(x);
            if !t.is_empty() {
                out.push(t.to_string());
            }
            return;
        }
        for c in kids(x) {
            walk(s, c, skip, out);
        }
    }
    let mut out = Vec::new();
    walk(s, n, skip, &mut out);
    out.join(" ")
}

/// The top-level definitions of a parsed file, by name (an export's declaration, a decorated definition's).
fn top_level<'t>(s: Src, root: Node<'t>) -> Vec<(String, Node<'t>, Node<'t>)> {
    let mut out = Vec::new();
    for child in named(root) {
        let node = match child.kind() {
            "export_statement" => field(child, "declaration").or_else(|| named(child).into_iter().find(|c| c.kind().ends_with("declaration"))),
            "decorated_definition" => field(child, "definition"),
            _ => Some(child),
        };
        let Some(node) = node else { continue };
        if node.kind() == "lexical_declaration" || node.kind() == "variable_declaration" {
            for d in named(node).into_iter().filter(|c| c.kind() == "variable_declarator") {
                if let Some(n) = field(d, "name").filter(|n| n.kind() == "identifier") {
                    out.push((s.text(n).to_string(), d, child));
                }
            }
            continue;
        }
        if node.kind() == "expression_statement" {
            let a = named(node).into_iter().next();
            let left = a.filter(|a| a.kind() == "assignment").and_then(|a| field(a, "left"));
            if let (Some(a), Some(left)) = (a, left.filter(|l| l.kind() == "identifier")) {
                out.push((s.text(left).to_string(), a, child));
            }
            continue;
        }
        if let Some(name) = field(node, "name") {
            let name = s.text(name);
            if !name.is_empty() {
                out.push((name.to_string(), node, child));
            }
        }
    }
    out
}

fn param_texts(s: Src, params: Option<Node>) -> Option<Vec<String>> {
    params.map(|p| named(p).into_iter().filter(|c| c.kind() != "comment").map(|c| s.text(c).to_string()).collect())
}

fn ts_members(s: Src, body: Node, is_class: bool) -> (IndexMap<String, Member>, Option<Vec<String>>) {
    let mut members = IndexMap::new();
    let mut ctor = None;
    for m in named(body) {
        let Some(name) = field(m, "name").map(|n| s.text(n).to_string()).filter(|n| !n.is_empty()) else { continue };
        let optional = kids(m).iter().any(|c| c.kind() == "?");
        match m.kind() {
            "property_signature" | "public_field_definition" | "field_definition" => {
                let ty = field(m, "type");
                // A class field with an initializer needs no value from whoever builds one.
                let optional = optional || (is_class && field(m, "value").is_some());
                members.insert(name.clone(), Member { name, optional, ty: ty.map(|t| tokens_of(s, t, None)).unwrap_or_default() });
            }
            "method_definition" if name == "constructor" => ctor = param_texts(s, field(m, "parameters")),
            "method_signature" | "method_definition" | "abstract_method_signature" => {
                let p = field(m, "parameters");
                let r = field(m, "return_type");
                let ty = format!("{} {}", p.map(|p| tokens_of(s, p, None)).unwrap_or_default(), r.map(|r| tokens_of(s, r, None)).unwrap_or_default());
                // Methods are never part of what a construction must provide on a class; on an interface they are.
                members.insert(name.clone(), Member { name, optional: optional || is_class, ty: mascc_stig_lang::js::trim(&ty).to_string() });
            }
            _ => {}
        }
    }
    (members, ctor)
}

fn union_parts(n: Node) -> Vec<Node> {
    if n.kind() == "union_type" {
        return named(n).into_iter().flat_map(union_parts).collect();
    }
    if n.kind() == "parenthesized_type" {
        let c = named(n);
        if c.len() == 1 {
            return union_parts(c[0]);
        }
    }
    vec![n]
}

fn members_def(s: Src, node: Node, body: Node, tokens: String, text: String, is_class: bool, ctor_null: bool) -> Def {
    let (members, ctor) = ts_members(s, body, is_class);
    Def {
        kind: DefKind::Members,
        tokens,
        text,
        header: Some(tokens_of(s, node, Some(body))),
        members: Some(members),
        ctor: if ctor_null { None } else { ctor },
        union: None,
        enum_like: false,
        value_object: false,
    }
}

fn ts_def(s: Src, node: Node) -> Def {
    let tokens = tokens_of(s, node, None);
    let text = s.text(node).to_string();
    match node.kind() {
        "interface_declaration" => match field(node, "body") {
            None => Def::plain(DefKind::Alias, tokens, text),
            Some(body) => members_def(s, node, body, tokens, text, false, true),
        },
        "class_declaration" | "abstract_class_declaration" => match field(node, "body") {
            None => Def::plain(DefKind::Other, tokens, text),
            Some(body) => members_def(s, node, body, tokens, text, true, false),
        },
        "type_alias_declaration" => {
            let Some(value) = field(node, "value") else { return Def::plain(DefKind::Alias, tokens, text) };
            if value.kind() == "object_type" {
                return members_def(s, node, value, tokens, text, false, true);
            }
            let parts = union_parts(value);
            if parts.len() > 1 || value.kind() == "literal_type" {
                let union = parts.iter().map(|p| (norm(s.text(*p)), norm(s.text(*p)))).collect();
                let header = Some(tokens_of(s, node, Some(value)));
                return Def { header, union: Some(union), ..Def::plain(DefKind::Union, tokens, text) };
            }
            Def::plain(DefKind::Alias, tokens, text)
        }
        "enum_declaration" => {
            let body = field(node, "body");
            let mut union = IndexMap::new();
            for m in body.map(named).unwrap_or_default() {
                if m.kind() == "comment" {
                    continue;
                }
                let name = if m.kind() == "enum_assignment" { field(m, "name").map(|n| s.text(n)) } else { Some(s.text(m)) };
                if let Some(name) = name.filter(|n| !n.is_empty()) {
                    union.insert(name.to_string(), norm(s.text(m)));
                }
            }
            let header = Some(match body {
                Some(b) => tokens_of(s, node, Some(b)),
                None => tokens.clone(),
            });
            Def { header, union: Some(union), enum_like: true, ..Def::plain(DefKind::Union, tokens, text) }
        }
        "function_declaration" | "generator_function_declaration" => Def::plain(DefKind::Function, tokens, text),
        "variable_declarator" => {
            let v = field(node, "value");
            if v.is_some_and(|v| matches!(v.kind(), "arrow_function" | "function_expression" | "function")) {
                return Def::plain(DefKind::Function, tokens, text);
            }
            let obj = v.and_then(object_literal);
            if let Some(obj) = obj {
                if let Some(members) = ts_object_keys(s, obj) {
                    let header = Some(tokens_of(s, node, Some(obj)));
                    return Def { header, members: Some(members), value_object: true, ..Def::plain(DefKind::Members, tokens, text) };
                }
            }
            Def::plain(DefKind::Other, tokens, text)
        }
        _ => Def::plain(DefKind::Other, tokens, text),
    }
}

/// The object literal a constant's value is: `{…}`, `{…} as const`, `{…} satisfies T`, `({…})`; None otherwise.
fn object_literal(v: Node) -> Option<Node> {
    let mut n = Some(v);
    while let Some(x) = n.filter(|x| matches!(x.kind(), "as_expression" | "satisfies_expression" | "parenthesized_expression")) {
        n = named(x).into_iter().find(|c| c.kind() != "comment");
    }
    n.filter(|x| x.kind() == "object")
}

/// `s.replace(/^(['"`])(.*)\1$/s, '$2')`.
fn unquote(s: &str) -> &str {
    let b = s.as_bytes();
    if b.len() >= 2 && matches!(b[0], b'\'' | b'"' | b'`') && b[b.len() - 1] == b[0] {
        &s[1..s.len() - 1]
    } else {
        s
    }
}

/// An object literal's keys as members (all required; a value compares by its tokens). None with a spread or a
/// computed key.
fn ts_object_keys(s: Src, obj: Node) -> Option<IndexMap<String, Member>> {
    let mut members = IndexMap::new();
    for c in named(obj) {
        if c.kind() == "comment" {
            continue;
        }
        let (key, value) = match c.kind() {
            "pair" => {
                let k = field(c, "key").filter(|k| matches!(k.kind(), "property_identifier" | "string" | "number"))?;
                (unquote(s.text(k)).to_string(), field(c, "value"))
            }
            "shorthand_property_identifier" => (s.text(c).to_string(), Some(c)),
            "method_definition" => {
                let k = field(c, "name").filter(|k| matches!(k.kind(), "property_identifier" | "string" | "number"))?;
                (unquote(s.text(k)).to_string(), Some(c))
            }
            _ => return None,
        };
        let ty = value.map(|v| tokens_of(s, v, None)).unwrap_or_default();
        members.insert(key.clone(), Member { name: key, optional: false, ty });
    }
    Some(members)
}

/// A Python dict literal's keys (string keys only). None with a `**` splat, a non-string key or a comprehension.
fn py_dict_keys(s: Src, d: Node) -> Option<IndexMap<String, Member>> {
    static PREFIX: OnceLock<Regex> = OnceLock::new();
    let prefix = PREFIX.get_or_init(|| Regex::new(r#"^[rRbBuU]+(['"])"#).unwrap());
    let mut members = IndexMap::new();
    for c in named(d) {
        if c.kind() == "comment" {
            continue;
        }
        if c.kind() != "pair" {
            return None;
        }
        let k = field(c, "key");
        let v = field(c, "value");
        let k = k.filter(|k| k.kind() == "string" && !named(*k).iter().any(|x| x.kind() == "interpolation"))?;
        let stripped = prefix.replace(s.text(k), "$1");
        let key = unquote(&stripped).to_string();
        members.insert(key.clone(), Member { name: key, optional: false, ty: v.map(|v| tokens_of(s, v, None)).unwrap_or_default() });
    }
    Some(members)
}

fn re(cell: &'static OnceLock<Regex>, pat: &str) -> &'static Regex {
    cell.get_or_init(|| Regex::new(pat).unwrap())
}

fn py_def(s: Src, node: Node, outer: Node) -> Def {
    let tokens = tokens_of(s, outer, None);
    let text = s.text(outer).to_string();
    if node.kind() == "function_definition" {
        return Def::plain(DefKind::Function, tokens, text);
    }
    if node.kind() == "assignment" {
        let mut v = field(node, "right");
        while let Some(x) = v.filter(|x| x.kind() == "parenthesized_expression") {
            v = named(x).into_iter().next();
        }
        if let Some(v) = v.filter(|v| v.kind() == "dictionary") {
            if let Some(members) = py_dict_keys(s, v) {
                let header = Some(tokens_of(s, outer, Some(v)));
                return Def { header, members: Some(members), value_object: true, ..Def::plain(DefKind::Members, tokens, text) };
            }
        }
        return Def::plain(DefKind::Other, tokens, text);
    }
    if node.kind() != "class_definition" {
        return Def::plain(DefKind::Other, tokens, text);
    }
    static CTOR_BASES: OnceLock<Regex> = OnceLock::new();
    static DECOS: OnceLock<Regex> = OnceLock::new();
    static CLASSVAR: OnceLock<Regex> = OnceLock::new();
    let body = field(node, "body");
    let decorators: Vec<String> =
        if outer.kind() == "decorated_definition" { named(outer).into_iter().filter(|c| c.kind() == "decorator").map(|d| tokens_of(s, d, None)).collect() } else { Vec::new() };
    let bases = field(node, "superclasses");
    let mut members = IndexMap::new();
    let mut fields: Vec<String> = Vec::new();
    let mut init: Option<Vec<String>> = None;
    for st in body.map(named).unwrap_or_default() {
        let def = if st.kind() == "decorated_definition" { field(st, "definition") } else { Some(st) };
        if let Some(def) = def.filter(|d| d.kind() == "function_definition") {
            let name = field(def, "name").map(|n| s.text(n).to_string());
            let params = param_texts(s, field(def, "parameters"));
            match name.as_deref() {
                Some("__init__") => init = params.map(|p| p.into_iter().skip(1).collect()),
                Some(n) if !n.is_empty() => {
                    let rt = field(def, "return_type").map(|r| tokens_of(s, r, None)).unwrap_or_default();
                    let ty = format!("{} {rt}", params.map(|p| p.join(", ")).unwrap_or_default());
                    members.insert(n.to_string(), Member { name: n.to_string(), optional: true, ty: mascc_stig_lang::js::trim(&ty).to_string() });
                }
                _ => {}
            }
            continue;
        }
        let a = if st.kind() == "expression_statement" { named(st).into_iter().next() } else { None };
        let Some(a) = a else { continue };
        let left = if a.kind() == "assignment" { field(a, "left") } else { None };
        let Some(left) = left.filter(|l| l.kind() == "identifier") else { continue };
        let ty = field(a, "type");
        let value = field(a, "right");
        let lt = s.text(left).to_string();
        members.insert(lt.clone(), Member { name: lt.clone(), optional: value.is_some(), ty: ty.map(|t| tokens_of(s, t, None)).unwrap_or_default() });
        if let Some(t) = ty {
            if !re(&CLASSVAR, r"(?-u:\b)ClassVar(?-u:\b)").is_match(s.text(t)) {
                fields.push(if value.is_some() { format!("{lt}=…") } else { lt });
            }
        }
    }
    let field_ctor = decorators.iter().any(|d| re(&DECOS, r"(?-u:\b)dataclass(?-u:\b)|(?-u:\b)attr\s*\.\s*s(?-u:\b)|(?-u:\b)define(?-u:\b)").is_match(d))
        || re(&CTOR_BASES, r"(?-u:\b)(?:NamedTuple|BaseModel|TypedDict)(?-u:\b)").is_match(bases.map(|b| s.text(b)).unwrap_or(""));
    let mut header_parts = decorators.clone();
    header_parts.push(bases.map(|b| tokens_of(s, b, None)).unwrap_or_default());
    let header = header_parts.join(" ");
    let ctor = if field_ctor && init.is_none() { Some(fields) } else { init };
    Def { header: Some(header), members: Some(members), ctor, ..Def::plain(DefKind::Members, tokens, text) }
}

type Defs = IndexMap<String, Def>;

fn all_defs(root: Node, src: &str, lang: Lang) -> Defs {
    let s = Src(src);
    let mut out = Defs::new();
    // A function overloaded or a class declared with an interface of the same name: the last one decides.
    for (name, node, outer) in top_level(s, root) {
        let d = if lang == Lang::Python { py_def(s, node, outer) } else { ts_def(s, node) };
        out.insert(name, d);
    }
    out
}

thread_local! {
    static DEF_CACHE: RefCell<HashMap<(Lang, String), Rc<Defs>>> = RefCell::new(HashMap::new());
}

/// The definition `name` in one version of its file (None: absent, or the file can't be parsed).
fn def_in(def_file: &str, content: Option<&str>, name: &str) -> Option<Def> {
    let lang = lang_for(def_file)?;
    let content = content?;
    // In a parse scope (a land, a check): remembered there, and the text is parsed once for all its names.
    let defs = if in_parse_scope() {
        memo_parsed("compat.defs", content, lang, |root, src| all_defs(root, src, lang), Defs::new)
    } else {
        let key = (lang, content.to_string());
        if let Some(d) = DEF_CACHE.with(|c| c.borrow().get(&key).cloned()) {
            d
        } else {
            let d = Rc::new(with_parsed_source(content, lang, |root, src| all_defs(root, src, lang), Defs::new()));
            DEF_CACHE.with(|c| {
                let mut c = c.borrow_mut();
                if c.len() > 500 {
                    c.clear();
                }
                c.insert(key, d.clone());
            });
            d
        }
    };
    defs.get(name).cloned()
}

// ---------------------------------------------------------------- uses

#[derive(Default)]
struct Construction {
    keys: HashSet<String>,
    spread: bool,
}

struct CallUse {
    positional: usize,
    keywords: Vec<String>,
    splat: bool,
}

#[derive(Default)]
struct UseShape {
    /// The line is an import or re-export statement.
    import_only: bool,
    /// Fields read on the line: name → the text that reads it (`f.callers`).
    accessed: HashMap<String, String>,
    /// Object literals the line builds as the type.
    constructions: Vec<Construction>,
    /// Constructor calls on the line (`new T(…)`, `T(…)` in Python).
    calls: Vec<CallUse>,
    /// Names on the line other than as a type: `T.X`, string literals (for union members).
    literals: IndexSet<String>,
    /// The line switches over a value: an added union member may break it.
    exhaustive: bool,
}

fn is_named(s: Src, n: Option<Node>, local: &str) -> bool {
    let Some(n) = n else { return false };
    match n.kind() {
        "type_identifier" | "identifier" => s.text(n) == local,
        "nested_type_identifier" | "member_expression" | "attribute" => s.text(n).ends_with(&format!(".{local}")),
        _ => false,
    }
}

/// `x.text.length <= 40 ? x.text : alt`.
fn short_or(t: &str, alt: impl FnOnce() -> String) -> String {
    if utf16_len(t) <= 40 {
        t.to_string()
    } else {
        alt()
    }
}

/// `.replace(/^['"]|['"]$/g, '')`.
fn strip_quotes(t: &str) -> &str {
    let t = t.strip_prefix(['\'', '"']).unwrap_or(t);
    t.strip_suffix(['\'', '"']).unwrap_or(t)
}

/// Every mention of the name on the use's line is in an import or a re-export: `import`, `from … import`,
/// `export { … } from`, `export { … }` (a statement of a line of its own or not, one line or several).
fn imports_only(u: &ResolvedUse, name: &str, local: &str) -> bool {
    let Some(lang) = lang_for(&u.path) else { return false };
    let row = u.line.wrapping_sub(1);
    with_parsed_source(
        &u.content,
        lang,
        |root, src| {
            let s = Src(src);
            let (mut seen, mut stack) = (false, vec![root]);
            while let Some(n) = stack.pop() {
                if n.end_position().row < row || n.start_position().row > row {
                    continue;
                }
                if matches!(n.kind(), "identifier" | "type_identifier" | "property_identifier") && n.start_position().row == row && (s.text(n) == name || s.text(n) == local) {
                    let mut p = n.parent();
                    while let Some(x) = p.filter(|x| !is_import(*x)) {
                        p = x.parent();
                    }
                    if p.is_none() {
                        return false;
                    }
                    seen = true;
                }
                stack.extend(named(n));
            }
            seen
        },
        false,
    )
}

fn is_import(n: Node) -> bool {
    match n.kind() {
        "import_statement" | "import_from_statement" | "future_import_statement" => true,
        "export_statement" => field(n, "declaration").is_none() && field(n, "value").is_none() && named(n).iter().any(|c| c.kind() == "export_clause"),
        _ => false,
    }
}

fn shape_of(u: &ResolvedUse, lang: Lang, local: &str) -> Option<UseShape> {
    let row = u.line.wrapping_sub(1);
    with_parsed_source(
        &u.content,
        lang,
        |root, src| {
            let s = Src(src);
            let mut st = Walk { s, row, local, shape: UseShape::default(), statements: 0, imports: 0 };
            st.walk(root);
            let mut shape = st.shape;
            shape.import_only = st.statements > 0 && st.imports == st.statements;
            Some(shape)
        },
        None,
    )
}

struct Walk<'a> {
    s: Src<'a>,
    row: usize,
    local: &'a str,
    shape: UseShape,
    statements: usize,
    imports: usize,
}

impl Walk<'_> {
    fn annotated(&self, t: Option<Node>) -> bool {
        let t = t.and_then(|t| if t.kind() == "type_annotation" { named(t).into_iter().next() } else { Some(t) });
        is_named(self.s, t, self.local)
    }

    /// The object's own type: `: T => ({…})`, `const x: T = {…}`, `{…} satisfies T`, `return {…}` in a function returning T.
    fn literal_for(&self, o: Node) -> bool {
        let mut p = o.parent();
        while let Some(x) = p.filter(|x| x.kind() == "parenthesized_expression") {
            p = x.parent();
        }
        let Some(p) = p else { return false };
        match p.kind() {
            "arrow_function" => self.annotated(field(p, "return_type")),
            "variable_declarator" => self.annotated(field(p, "type")),
            "satisfies_expression" => is_named(self.s, named(p).last().copied(), self.local),
            "return_statement" => {
                let mut f = p.parent();
                while let Some(x) = f.filter(|x| !matches!(x.kind(), "function_declaration" | "arrow_function" | "function_expression" | "method_definition")) {
                    f = x.parent();
                }
                self.annotated(f.and_then(|f| field(f, "return_type")))
            }
            _ => false,
        }
    }

    fn walk(&mut self, n: Node) {
        let s = self.s;
        let row = self.row;
        if n.end_position().row < row || n.start_position().row > row {
            return;
        }
        if n.start_position().row == row {
            if let Some(p) = n.parent() {
                if matches!(p.kind(), "program" | "module" | "statement_block" | "block" | "class_body") {
                    self.statements += 1;
                    if matches!(n.kind(), "import_statement" | "import_from_statement" | "future_import_statement")
                        || (n.kind() == "export_statement" && field(n, "source").is_some())
                    {
                        self.imports += 1;
                    }
                }
            }
            let shape = &mut self.shape;
            match n.kind() {
                "member_expression" | "attribute" => {
                    let p = field(n, if n.kind() == "member_expression" { "property" } else { "attribute" });
                    if let Some(p) = p {
                        let pt = s.text(p);
                        shape.accessed.insert(pt.to_string(), short_or(s.text(n), || format!(".{pt}")));
                        if is_named(s, field(n, "object"), self.local) {
                            shape.literals.insert(pt.to_string());
                        }
                    }
                }
                "subscript_expression" | "subscript" => {
                    // `x['k']` (TS), `x['k']` (Python): a read of the key, as `x.k`.
                    let idx = field(n, "index").or_else(|| field(n, "subscript"));
                    if let Some(idx) = idx {
                        if idx.kind() == "string" && !named(idx).iter().any(|x| matches!(x.kind(), "template_substitution" | "interpolation")) {
                            let it = s.text(idx);
                            shape.accessed.insert(unquote(it).to_string(), short_or(s.text(n), || format!("[{it}]")));
                        }
                    }
                }
                "object_pattern" => {
                    for c in named(n) {
                        let k = match c.kind() {
                            "shorthand_property_identifier_pattern" => Some(s.text(c).to_string()),
                            "pair_pattern" | "object_assignment_pattern" => field(c, "key").or_else(|| named(c).into_iter().next()).map(|k| s.text(k).to_string()),
                            _ => None,
                        };
                        if let Some(k) = k.filter(|k| !k.is_empty()) {
                            shape.accessed.insert(k.clone(), format!("{{ {k} }}"));
                        }
                    }
                }
                "object" => {
                    if self.literal_for(n) {
                        let mut con = Construction::default();
                        for c in named(n) {
                            match c.kind() {
                                "pair" => {
                                    con.keys.insert(strip_quotes(field(c, "key").map(|k| s.text(k)).unwrap_or("")).to_string());
                                }
                                "shorthand_property_identifier" => {
                                    con.keys.insert(s.text(c).to_string());
                                }
                                "method_definition" => {
                                    con.keys.insert(field(c, "name").map(|k| s.text(k)).unwrap_or("").to_string());
                                }
                                "spread_element" => con.spread = true,
                                _ => {}
                            }
                        }
                        self.shape.constructions.push(con);
                    }
                }
                "new_expression" | "call" => {
                    let fun = field(n, if n.kind() == "call" { "function" } else { "constructor" });
                    let args = field(n, "arguments");
                    // `x.get('k')` (Python): a read of the key.
                    let first = args.and_then(|a| named(a).into_iter().next());
                    if n.kind() == "call" {
                        if let (Some(f), Some(first)) = (fun, first) {
                            if f.kind() == "attribute" && field(f, "attribute").map(|a| s.text(a)) == Some("get") && first.kind() == "string" {
                                let ft = s.text(first);
                                shape.accessed.insert(unquote(ft).to_string(), short_or(s.text(n), || format!(".get({ft})")));
                            }
                        }
                    }
                    if let Some(args) = args.filter(|_| is_named(s, fun, self.local)) {
                        let mut call = CallUse { positional: 0, keywords: Vec::new(), splat: false };
                        for a in named(args) {
                            match a.kind() {
                                "comment" => {}
                                "keyword_argument" => call.keywords.push(field(a, "name").map(|x| s.text(x)).unwrap_or("").to_string()),
                                "list_splat" | "dictionary_splat" | "spread_element" => call.splat = true,
                                _ => call.positional += 1,
                            }
                        }
                        self.shape.calls.push(call);
                    }
                }
                "string" => {
                    shape.literals.insert(s.text(n).to_string());
                }
                "switch_case" | "case_clause" | "switch_statement" | "match_statement" => shape.exhaustive = true,
                "generic_type" => {
                    let c = named(n);
                    if c.first().map(|x| s.text(*x)) == Some("Record") && c.get(1).is_some_and(|a| named(*a).into_iter().any(|t| is_named(s, Some(t), self.local))) {
                        shape.exhaustive = true;
                    }
                }
                "mapped_type_clause" => {
                    if named(n).into_iter().any(|t| is_named(s, Some(t), self.local)) {
                        shape.exhaustive = true;
                    }
                }
                _ => {}
            }
        }
        if matches!(n.kind(), "switch_case" | "switch_default" | "case_clause") && n.start_position().row <= row {
            self.shape.exhaustive = true;
        }
        for c in kids(n) {
            self.walk(c);
        }
    }
}

// ---------------------------------------------------------------- the judgement

fn tick(s: &str) -> String {
    format!("`{s}`")
}

fn names(xs: &[String], max: usize) -> String {
    let shown: Vec<String> = xs.iter().take(max).map(|x| tick(x)).collect();
    let shown = shown.join(", ");
    if xs.len() > max {
        format!("{shown} (+{} more)", xs.len() - max)
    } else {
        shown
    }
}

fn names3(xs: &[String]) -> String {
    names(xs, 3)
}

fn plural(n: usize, w: &str) -> String {
    if n == 1 {
        w.to_string()
    } else {
        format!("{w}s")
    }
}

/// `s.trimEnd()`.
fn trim_end(s: &str) -> &str {
    s.trim_end_matches(mascc_stig_lang::js::is_space)
}

fn short_diff(a: &str, b: &str) -> Option<Vec<String>> {
    let x: Vec<&str> = a.split('\n').map(trim_end).collect();
    let y: Vec<&str> = b.split('\n').map(trim_end).collect();
    let mut i = 0;
    while i < x.len() && i < y.len() && x[i] == y[i] {
        i += 1;
    }
    let mut j = 0;
    while j < x.len() - i && j < y.len() - i && x[x.len() - 1 - j] == y[y.len() - 1 - j] {
        j += 1;
    }
    let mut out: Vec<String> = x[i..x.len() - j].iter().map(|l| format!("-{l}")).collect();
    out.extend(y[i..y.len() - j].iter().map(|l| format!("+{l}")));
    (!out.is_empty() && out.len() <= MAX_DIFF).then_some(out)
}

/// `s.length <= n ? s : s.slice(0, n - 1) + '…'` (UTF-16 units).
pub fn clip(s: &str, n: usize) -> String {
    if utf16_len(s) <= n {
        s.to_string()
    } else {
        format!("{}…", slice_utf16_prefix(s, n.saturating_sub(1)))
    }
}

struct MemberChange {
    added_optional: Vec<String>,
    added_required: Vec<String>,
    removed: Vec<String>,
    retyped: Vec<String>,
    now_required: Vec<String>,
    now_optional: Vec<String>,
    header: bool,
    ctor: bool,
}

/// What changed in a members definition, as the parts a use is judged against.
fn member_change(a: &Def, b: &Def) -> MemberChange {
    let empty = IndexMap::new();
    let am = a.members.as_ref().unwrap_or(&empty);
    let bm = b.members.as_ref().unwrap_or(&empty);
    let mut c = MemberChange {
        added_optional: vec![],
        added_required: vec![],
        removed: vec![],
        retyped: vec![],
        now_required: vec![],
        now_optional: vec![],
        header: a.header.as_deref().unwrap_or("") != b.header.as_deref().unwrap_or(""),
        ctor: a.ctor != b.ctor,
    };
    for (k, m) in bm {
        match am.get(k) {
            None => {
                if m.optional {
                    c.added_optional.push(k.clone())
                } else {
                    c.added_required.push(k.clone())
                }
            }
            Some(o) => {
                if o.ty != m.ty {
                    c.retyped.push(k.clone());
                }
                if o.optional && !m.optional {
                    c.now_required.push(k.clone());
                }
                if !o.optional && m.optional {
                    c.now_optional.push(k.clone());
                }
            }
        }
    }
    for k in am.keys() {
        if !bm.contains_key(k) {
            c.removed.push(k.clone());
        }
    }
    c
}

/// Whether a use written against `from` (the defining file's version it rests on) still holds against `to`.
/// `name`: the definition's name in `def_file` (top level). The use is one line, resolved to the definition by the caller.
pub fn judge_use(def_file: &str, from: Option<&str>, to: Option<&str>, name: &str, u: &ResolvedUse) -> UseJudgement {
    let local = u.local.as_deref().unwrap_or(name);
    let unjudged = UseJudgement { verdict: Verdict::Unknown, kind: DefKind::Other, change: format!("changed {}", tick(name)), use_: String::new(), diff: None, cosmetic: false };
    if name.contains('.') {
        return unjudged;
    }
    let a = def_in(def_file, from, name);
    let b = def_in(def_file, to, name);
    let (a, b) = match (a, b) {
        (None, None) => return unjudged,
        (Some(a), None) => {
            return UseJudgement { verdict: Verdict::Breaks, kind: a.kind, change: format!("removed {}", tick(name)), use_: format!("uses {}", tick(local)), diff: None, cosmetic: false }
        }
        (None, Some(b)) => {
            return UseJudgement { verdict: Verdict::Compatible, kind: b.kind, change: format!("added {}", tick(name)), use_: format!("uses {}", tick(local)), diff: None, cosmetic: false }
        }
        (Some(a), Some(b)) => (a, b),
    };
    let diff = short_diff(&a.text, &b.text);
    if a.tokens == b.tokens {
        return UseJudgement {
            verdict: Verdict::Compatible,
            kind: b.kind,
            change: format!("changed only comments or whitespace in {}", tick(name)),
            use_: format!("uses {}", tick(local)),
            diff,
            cosmetic: true,
        };
    }
    let j = if a.kind == DefKind::Function && b.kind == DefKind::Function {
        judge_function(def_file, from.unwrap_or(""), to.unwrap_or(""), name, u, diff)
    } else {
        match lang_for(&u.path).filter(|_| a.kind == b.kind && a.kind != DefKind::Other) {
            None => UseJudgement { kind: if a.kind == b.kind { a.kind } else { DefKind::Alias }, diff, ..unjudged },
            Some(lang) => match shape_of(u, lang, local) {
                None => UseJudgement { kind: a.kind, diff, ..unjudged },
                Some(shape) => judge_type(&a, &b, name, local, &shape, lang, diff),
            },
        }
    };
    // An import or a re-export (`from ._events import EVENT_KINDS`, `export { X } from './x'`) depends on the name, not
    // on its value or its signature: only removing the name breaks it (above). The lines that use it say the rest.
    if j.verdict != Verdict::Compatible && imports_only(u, name, local) {
        return UseJudgement { verdict: Verdict::Compatible, use_: format!("imports {}", tick(local)), ..j };
    }
    j
}

/// The type part alone (members, unions, aliases): what `uses_peer_form` asks when the definition is not a function.
pub fn judge_type_use(def_file: &str, from: Option<&str>, to: Option<&str>, name: &str, u: &ResolvedUse) -> Option<UseJudgement> {
    let a = def_in(def_file, from, name)?;
    let b = def_in(def_file, to, name)?;
    if a.kind == DefKind::Function || b.kind == DefKind::Function {
        return None;
    }
    let j = judge_use(def_file, from, to, name, u);
    (j.kind != DefKind::Other).then_some(j)
}

/// `judge_type_use` as mascc-stig-lang's `TypeUseJudge` (`uses_peer_form`'s judge of non-function changes).
pub fn type_use_judge(def_file: &str, from: &str, to: &str, name: &str, path: &str, content: &str, line: usize) -> Option<TypeUseVerdict> {
    judge_type_use(def_file, Some(from), Some(to), name, &ResolvedUse::new(path, content, line)).map(|j| match j.verdict {
        Verdict::Compatible => TypeUseVerdict::Fits,
        Verdict::Breaks => TypeUseVerdict::Breaks,
        Verdict::Unknown => TypeUseVerdict::Unknown,
    })
}

/// src/callers.ts usesPeerForm with src/compat.ts's judgement of types: which version of a definition a work's code
/// uses (Some(true): some use fits only `after`, the peer's; Some(false): every use fits `before`; None: can't tell).
pub fn uses_peer_form(def_file: &str, before: Option<&str>, after: Option<&str>, name: &str, work: &[WorkLines], strict: bool) -> Option<bool> {
    lang_uses_peer_form(def_file, before, after, name, work, strict, &type_use_judge)
}

/// `s.replace(new RegExp('(?<![\\w$])' + name + '(?![\\w$])', 'g'), replacement)`, with JavaScript's replacement
/// patterns (`$$`, `$&`, `` $` ``, `$'`) in `replacement`.
fn replace_ident(s: &str, name: &str, replacement: &str) -> String {
    if name.is_empty() {
        return s.to_string();
    }
    let mut out = String::new();
    let mut last = 0;
    let mut at = 0;
    while let Some(k) = s[at..].find(name) {
        let i = at + k;
        let before = s[..i].chars().next_back();
        let after = s[i + name.len()..].chars().next();
        if !before.is_some_and(is_ident) && !after.is_some_and(is_ident) {
            out.push_str(&s[last..i]);
            out.push_str(&expand_replacement(replacement, s, i, i + name.len()));
            last = i + name.len();
            at = last;
        } else {
            at = i + s[i..].chars().next().map_or(1, char::len_utf8);
        }
    }
    out.push_str(&s[last..]);
    out
}

fn expand_replacement(r: &str, s: &str, start: usize, end: usize) -> String {
    let mut out = String::new();
    let mut chars = r.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '$' {
            out.push(c);
            continue;
        }
        match chars.peek() {
            Some('$') => {
                out.push('$');
                chars.next();
            }
            Some('&') => {
                out.push_str(&s[start..end]);
                chars.next();
            }
            Some('`') => {
                out.push_str(&s[..start]);
                chars.next();
            }
            Some('\'') => {
                out.push_str(&s[end..]);
                chars.next();
            }
            _ => out.push('$'),
        }
    }
    out
}

fn judge_function(def_file: &str, from: &str, to: &str, name: &str, u: &ResolvedUse, diff: Option<Vec<String>>) -> UseJudgement {
    let lang = lang_for(def_file).expect("a function definition has a language");
    // uses_peer_form(before, after): true when the use fits only `after`'s form. Here `after` is the version it was
    // written against, so true is a use the target's version doesn't accept.
    let lines: HashSet<usize> = [u.line].into_iter().collect();
    let work = [WorkLines { path: &u.path, content: &u.content, lines: &lines }];
    let peer = uses_peer_form(def_file, Some(to), Some(from), name, &work, true);
    let callee = callee_changes(def_file, &symbol_diff(from, to, lang).unwrap_or_default()).into_iter().find(|c| c.name == name);
    let sig = |t: &str| clip(&extract_symbols(t, lang).into_iter().find(|x| x.qualname == name).map(|x| x.signature_text).unwrap_or_else(|| name.to_string()), 70);
    let change = match &callee {
        Some(c) => replace_ident(&change_words(c), name, &tick(name)),
        None => format!("changed the signature of {}", tick(name)),
    };
    let use_words = format!("uses {} as {}", tick(u.local.as_deref().unwrap_or(name)), tick(&sig(from)));
    let now = match &callee {
        Some(c) if !c.removed && c.params.is_some() => format!(" (now {})", tick(&sig(to))),
        _ => String::new(),
    };
    let verdict = match peer {
        Some(false) => Verdict::Compatible,
        Some(true) => Verdict::Breaks,
        None => Verdict::Unknown,
    };
    UseJudgement { verdict, kind: DefKind::Function, change: format!("{change}{now}"), use_: use_words, diff, cosmetic: false }
}

fn judge_type(a: &Def, b: &Def, name: &str, local: &str, s: &UseShape, lang: Lang, diff: Option<Vec<String>>) -> UseJudgement {
    let mut breaks: Vec<String> = Vec::new();
    let mut maybe: Vec<String> = Vec::new();
    let change: String;
    let dotted = |ks: &[String]| -> Vec<String> { ks.iter().map(|k| format!("{name}.{k}")).collect() };
    if a.kind == DefKind::Members {
        let c = member_change(a, b);
        let mut parts: Vec<String> = Vec::new();
        let vo = a.value_object && b.value_object;
        if vo && !c.added_required.is_empty() {
            parts.push(format!("gained {}", names3(&c.added_required)));
        }
        if !c.added_optional.is_empty() {
            parts.push(format!("gained optional {} {}", plural(c.added_optional.len(), "field"), names3(&c.added_optional)));
        }
        if !vo && !c.added_required.is_empty() {
            parts.push(format!("gained required {} {}", plural(c.added_required.len(), "field"), names3(&c.added_required)));
        }
        if !c.removed.is_empty() {
            parts.push(format!("lost {}", names3(&dotted(&c.removed))));
        }
        if !c.retyped.is_empty() {
            parts.push(format!("changed {} of {}", if vo { "the value" } else { "the type" }, names3(&dotted(&c.retyped))));
        }
        if !c.now_required.is_empty() {
            parts.push(format!("made {} required", names3(&c.now_required)));
        }
        if !c.now_optional.is_empty() {
            parts.push(format!("made {} optional", names3(&c.now_optional)));
        }
        if c.ctor {
            parts.push("changed its constructor".into());
        }
        if c.header {
            parts.push(
                if vo {
                    "changed its declaration"
                } else if lang == Lang::Python {
                    "changed its bases or decorators"
                } else {
                    "changed what it extends or its type parameters"
                }
                .into(),
            );
        }
        let mut ch = format!("{} {}", tick(name), if parts.is_empty() { "changed".to_string() } else { parts.join(", ") });
        if c.removed.len() == 1 && parts.len() == 1 {
            ch = format!("removed {}", tick(&format!("{name}.{}", c.removed[0])));
        }
        change = ch;
        if !s.import_only {
            let mut gone: IndexSet<&String> = c.removed.iter().collect();
            gone.extend(c.retyped.iter());
            for k in &gone {
                if let Some(t) = s.accessed.get(*k) {
                    let tail = if vo && c.retyped.contains(k) { ", whose value changed" } else { "" };
                    breaks.push(format!("reads {}{tail}", tick(t)));
                }
            }
            for k in &c.now_optional {
                if let Some(t) = s.accessed.get(k) {
                    maybe.push(format!("reads {}, which may now be missing", tick(t)));
                }
            }
            for o in &s.constructions {
                let set: Vec<String> = gone.iter().filter(|k| o.keys.contains(**k) && c.removed.contains(k)).map(|k| (*k).clone()).collect();
                let retyped_set: Vec<String> = c.retyped.iter().filter(|k| o.keys.contains(*k)).cloned().collect();
                if !set.is_empty() {
                    breaks.push(format!("sets {}", names3(&set)));
                }
                if !retyped_set.is_empty() {
                    maybe.push(format!("sets {}, whose type changed", names3(&retyped_set)));
                }
                let lacking: Vec<String> = c.added_required.iter().chain(c.now_required.iter()).filter(|k| !o.keys.contains(*k)).cloned().collect();
                if !lacking.is_empty() {
                    let msg = format!("builds a {} without {}{}", tick(local), names3(&lacking), if o.spread { " (unless the spread value has it)" } else { "" });
                    if o.spread {
                        maybe.push(msg)
                    } else {
                        breaks.push(msg)
                    }
                }
            }
            if c.ctor {
                for call in &s.calls {
                    let (Some(params), Some(_)) = (b.ctor.as_ref(), a.ctor.as_ref()) else {
                        maybe.push(format!("constructs a {}", tick(local)));
                        continue;
                    };
                    let ok = accepts(params, call.positional, &call.keywords, call.splat, lang, local);
                    match ok.ok {
                        Some(false) => breaks.push(format!("constructs a {}: {}", tick(local), ok.why)),
                        None => maybe.push(format!("constructs a {} with a spread", tick(local))),
                        Some(true) => {}
                    }
                }
            }
            if c.header && breaks.is_empty() {
                maybe.push(format!("uses {}", tick(local)));
            }
        }
    } else if a.kind == DefKind::Union {
        let empty = IndexMap::new();
        let au = a.union.as_ref().unwrap_or(&empty);
        let bu = b.union.as_ref().unwrap_or(&empty);
        let added: Vec<String> = bu.keys().filter(|k| !au.contains_key(*k)).cloned().collect();
        let removed: Vec<String> = au.keys().filter(|k| !bu.contains_key(*k)).cloned().collect();
        let revalued: Vec<String> = bu.keys().filter(|k| au.get(*k).is_some_and(|v| Some(v) != bu.get(*k))).cloned().collect();
        let header = a.header.as_deref().unwrap_or("") != b.header.as_deref().unwrap_or("");
        let mut parts: Vec<String> = Vec::new();
        if !added.is_empty() {
            parts.push(format!("gained {} {}", plural(added.len(), "member"), names3(&added)));
        }
        if !removed.is_empty() {
            parts.push(format!("lost {} {}", plural(removed.len(), "member"), names3(&removed)));
        }
        if !revalued.is_empty() {
            parts.push(format!("changed the value of {}", names3(&revalued)));
        }
        if header {
            parts.push("changed its type parameters".into());
        }
        change = format!("{} {}", tick(name), if parts.is_empty() { "changed".to_string() } else { parts.join(", ") });
        if !s.import_only {
            let squote = |x: &str| -> String {
                let x = x.strip_prefix('"').map(|r| format!("'{r}")).unwrap_or_else(|| x.to_string());
                match x.strip_suffix('"') {
                    Some(r) => format!("{r}'"),
                    None => x,
                }
            };
            let is_named_member = |k: &str| {
                if a.enum_like {
                    s.literals.contains(k)
                } else {
                    s.literals.contains(k) || s.literals.iter().any(|l| squote(l) == squote(k))
                }
            };
            for k in &removed {
                if is_named_member(k) {
                    let shown = if a.enum_like { format!("{local}.{k}") } else { k.clone() };
                    breaks.push(format!("uses {}, which it no longer has", tick(&shown)));
                }
            }
            for k in &revalued {
                if is_named_member(k) {
                    maybe.push(format!("uses {}", tick(&format!("{local}.{k}"))));
                }
            }
            if !added.is_empty() && s.exhaustive {
                maybe.push(format!("may switch over every member of {}", tick(local)));
            }
            if header {
                maybe.push(format!("uses {}", tick(local)));
            }
        }
    } else {
        change = format!("changed the type {}", tick(name));
        if !s.import_only {
            maybe.push(format!("uses {}", tick(local)));
        }
    }
    if !breaks.is_empty() {
        return UseJudgement { verdict: Verdict::Breaks, kind: a.kind, change, use_: breaks.join("; "), diff, cosmetic: false };
    }
    if !maybe.is_empty() {
        return UseJudgement { verdict: Verdict::Unknown, kind: a.kind, change, use_: maybe.join("; "), diff, cosmetic: false };
    }
    let how = if s.import_only {
        format!("imports {}", tick(local))
    } else if a.value_object && b.value_object {
        if !s.accessed.is_empty() {
            "reads only keys both versions have".to_string()
        } else {
            format!("uses {}", tick(local))
        }
    } else if !s.constructions.is_empty() {
        format!("builds a {} that still fits", tick(local))
    } else if !s.calls.is_empty() {
        format!("constructs a {} the new constructor accepts", tick(local))
    } else {
        format!("uses {} as a type only", tick(local))
    };
    UseJudgement { verdict: Verdict::Compatible, kind: a.kind, change, use_: how, diff, cosmetic: false }
}

/// The most a finding's text says about the change and the use, without the line: about 200 characters.
pub const MAX_JUDGEMENT_TEXT: usize = 200;

/// "main: `Finding` gained required field `x`; your line builds a `Finding` without `x`", bounded to
/// MAX_JUDGEMENT_TEXT (the change and the use each clipped). `where_`: who has the new version.
pub fn judgement_text(j: &UseJudgement, where_: &str, whose: &str) -> String {
    let tail = if j.verdict == Verdict::Unknown && j.kind != DefKind::Function && j.kind != DefKind::Other { ": may be affected" } else { "" };
    let budget = MAX_JUDGEMENT_TEXT as f64 - utf16_len(where_) as f64 - utf16_len(whose) as f64 - utf16_len(tail) as f64 - 8.0;
    let change = clip(&j.change, (budget * 0.55).floor().max(40.0) as usize);
    let use_ = if j.use_.is_empty() { String::new() } else { clip(&j.use_, (budget - utf16_len(&change) as f64).max(30.0) as usize) };
    let use_part = if use_.is_empty() { String::new() } else { format!("; {whose} {use_}") };
    format!("{where_}: {change}{use_part}{tail}")
}

/// `judgement_text` with the TypeScript default `whose` ("your line").
pub fn judgement_text_default(j: &UseJudgement, where_: &str) -> String {
    judgement_text(j, where_, "your line")
}

/// A Python class's fields and constructor, as a key: two versions with the same key build and read the same.
pub fn class_key(def_file: &str, content: Option<&str>, name: &str) -> Option<String> {
    let d = def_in(def_file, content, name)?;
    if d.kind != DefKind::Members {
        return None;
    }
    let members: Vec<serde_json::Value> =
        d.members.as_ref().map(|m| m.values().map(|m| format!("{}{}:{}", m.name, if m.optional { "?" } else { "" }, m.ty).into()).collect()).unwrap_or_default();
    let v = serde_json::json!([d.header, members, d.ctor]);
    Some(mascc_stig_core::json::stringify(&v))
}
