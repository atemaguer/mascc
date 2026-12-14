//! Syntactic interface dependencies: lexical bindings and explicit module
//! imports resolved per file, and `NameRefs`, the resolver every rule asks "does this use refer to that symbol?".
//! Deliberately not type inference or a compiler's module resolver.
//!
//! Offsets (`index`) are byte offsets into the file's text; call shapes are keyed by them.

use std::cell::RefCell;
use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, HashSet, VecDeque};
use std::hash::{Hash, Hasher};
use std::rc::Rc;

use indexmap::{IndexMap, IndexSet};
use serde::{Deserialize, Serialize};
use tree_sitter::Node;

use crate::js::{posix, utf16_cmp};
use crate::parse::{can_parse_source, field, in_parse_scope, lang_for, line, memo_parsed, named_children, text, with_parsed_source, Lang};
use crate::Range;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InterfaceReference {
    pub line: usize,
    /// Definition name, before any import alias.
    pub name: String,
    /// None: this file. Otherwise the literal module specifier.
    pub source: Option<String>,
    /// Where the referring identifier starts (byte offset): call sites are matched to it.
    pub index: usize,
    /// No binding in the file declares it (a global, a builtin, or a name a star import brings in).
    pub free: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reexport {
    pub exported: String,
    pub name: String,
    pub source: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Import {
    /// The imported name ('*': the module itself, 'default').
    pub name: String,
    pub source: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReferenceIndex {
    /// Per line, the references (one per name and source).
    pub lines: IndexMap<usize, Vec<InterfaceReference>>,
    /// JS/TS exported name -> local definition name. Python module names are public.
    pub exports: IndexMap<String, String>,
    /// Every reference, also repeats on one line, in source order.
    pub all: Vec<InterfaceReference>,
    /// Python `from m import *`: the modules whose names a free name may be.
    pub stars: Vec<String>,
    /// JS/TS `export { a as b } from './x'` (exported b, name a) and `export * from './x'` (exported and name '*').
    pub reexports: Vec<Reexport>,
    /// Top-level imports: local name -> the imported name and its module.
    pub imports: IndexMap<String, Import>,
}

const FUNCTIONS: &[&str] = &[
    "function_declaration", "generator_function_declaration", "function_expression", "generator_function", "function",
    "arrow_function", "method_definition", "function_definition", "lambda",
];
const CLASSES: &[&str] = &["class_declaration", "abstract_class_declaration", "class_definition"];
const TYPE_SCOPES: &[&str] = &["interface_declaration", "type_alias_declaration"];
const IDENTIFIERS: &[&str] = &["identifier", "type_identifier", "shorthand_property_identifier"];

/// The reference index of one text.
pub fn interface_references(content: &str, lang: Lang) -> ReferenceIndex {
    with_parsed_source(content, lang, |root, src| index_references(root, src, lang), ReferenceIndex::default())
}

thread_local! {
    static RECENT: RefCell<VecDeque<(Lang, String, Rc<ReferenceIndex>)>> = const { RefCell::new(VecDeque::new()) };
}

/// `interface_references`, remembered: for every text in an open parse scope, else for the last 32 texts.
pub fn cached_references(content: &str, lang: Lang) -> Rc<ReferenceIndex> {
    if in_parse_scope() {
        return memo_parsed("references", content, lang, |root, src| index_references(root, src, lang), ReferenceIndex::default);
    }
    let hit = RECENT.with(|r| {
        let mut r = r.borrow_mut();
        let at = r.iter().position(|(l, c, _)| *l == lang && c == content)?;
        let e = r.remove(at)?;
        let idx = e.2.clone();
        r.push_back(e);
        Some(idx)
    });
    if let Some(h) = hit {
        return h;
    }
    let index = Rc::new(interface_references(content, lang));
    RECENT.with(|r| {
        let mut r = r.borrow_mut();
        r.push_back((lang, content.to_string(), index.clone()));
        if r.len() > 32 {
            r.pop_front();
        }
    });
    index
}

/// A literal string's text (None: not a plain literal).
fn literal(node: Option<Node>, src: &str) -> Option<String> {
    let node = node.filter(|n| n.kind() == "string")?;
    if named_children(node).iter().any(|c| !matches!(c.kind(), "string_fragment" | "string_start" | "string_content" | "string_end")) {
        return None;
    }
    Some(strip_quotes(text(node, src)).to_string())
}

/// `s.slice(1, -1)`.
fn strip_quotes(s: &str) -> &str {
    let mut it = s.char_indices();
    let start = it.next().map(|(_, c)| c.len_utf8()).unwrap_or(0);
    let end = s.char_indices().next_back().map(|(i, _)| i).unwrap_or(0);
    if end <= start {
        ""
    } else {
        &s[start..end]
    }
}

/// The class named by a type annotation (`: WorkImpl`, `-> WorkImpl`), or None for anything else.
fn type_name(node: Option<Node>, src: &str) -> Option<String> {
    let mut t = node;
    while let Some(n) = t.filter(|n| n.kind() == "type_annotation" || n.kind() == "type") {
        t = named_children(n).into_iter().next();
    }
    t.filter(|n| n.kind() == "type_identifier" || n.kind() == "identifier").map(|n| text(n, src).to_string())
}

#[derive(Clone, Debug)]
struct Binding {
    name: String,
    source: Option<String>,
    local: bool,
    class: bool,
    ty: Option<String>,
}

struct ScopeData {
    parent: Option<usize>,
    bindings: HashMap<String, Binding>,
    function: bool,
    class_name: Option<String>,
}

struct Indexer<'s> {
    src: &'s str,
    python: bool,
    out: ReferenceIndex,
    scopes: Vec<ScopeData>,
    /// By node (the TypeScript build keys by type and offset: the same, as nodes sharing both share their scope).
    node_scopes: HashMap<usize, usize>,
    declarations: HashSet<usize>,
    imports: HashSet<usize>,
}

const GLOBAL: usize = 0;

impl<'s> Indexer<'s> {
    fn t(&self, n: Node) -> &'s str {
        text(n, self.src)
    }

    fn add(&mut self, node: Node, name: &str, source: Option<&str>, free: bool) {
        let l = line(node);
        let r = InterfaceReference { line: l, name: name.to_string(), source: source.map(str::to_string), index: node.start_byte(), free };
        self.out.all.push(r.clone());
        let refs = self.out.lines.entry(l).or_default();
        if !refs.iter().any(|x| x.name == name && x.source.as_deref() == source) {
            refs.push(r);
        }
    }

    fn bind(&mut self, node: Node, scope: usize, source: Option<&str>, name: Option<&str>) {
        self.declarations.insert(node.start_byte());
        let key = self.t(node).to_string();
        let name = name.map(str::to_string).unwrap_or_else(|| key.clone());
        let local = scope != GLOBAL && source.is_none();
        if scope == GLOBAL {
            if let Some(s) = source {
                self.out.imports.insert(key.clone(), Import { name: name.clone(), source: s.to_string() });
            }
        }
        self.scopes[scope].bindings.insert(key, Binding { name, source: source.map(str::to_string), local, class: false, ty: None });
    }

    /// The value bound to `node` (an identifier) is an instance of the class `ty`.
    fn typed(&mut self, node: Option<Node>, scope: usize, ty: Option<String>) {
        let (Some(node), Some(ty)) = (node.filter(|n| n.kind() == "identifier"), ty) else { return };
        let key = self.t(node);
        if let Some(b) = self.scopes[scope].bindings.get_mut(key) {
            b.ty = Some(ty);
        }
    }

    /// The class a value is an instance of: `new WorkImpl()`; in Python, `WorkImpl()` (a capitalized name).
    fn instance_of(&self, value: Option<Node>) -> Option<String> {
        let value = value?;
        if value.kind() == "new_expression" {
            return type_name(field(value, "constructor"), self.src);
        }
        if self.python && value.kind() == "call" {
            let f = field(value, "function")?;
            let t = self.t(f);
            return (f.kind() == "identifier" && t.starts_with(|c: char| c.is_ascii_uppercase())).then(|| t.to_string());
        }
        None
    }

    fn pattern(&mut self, node: Option<Node>, scope: usize) {
        let Some(node) = node else { return };
        match node.kind() {
            "identifier" | "shorthand_property_identifier_pattern" => self.bind(node, scope, None, None),
            "pair_pattern" => self.pattern(field(node, "value"), scope),
            "assignment_pattern" | "object_assignment_pattern" => self.pattern(field(node, "left"), scope),
            "required_parameter" | "optional_parameter" => {
                self.pattern(field(node, "pattern"), scope);
                let ty = type_name(field(node, "type"), self.src);
                self.typed(field(node, "pattern"), scope, ty);
            }
            "default_parameter" | "typed_default_parameter" => {
                self.pattern(field(node, "name"), scope);
                if node.kind() == "typed_default_parameter" {
                    let ty = type_name(field(node, "type"), self.src);
                    self.typed(field(node, "name"), scope, ty);
                }
            }
            "typed_parameter" => {
                let kids = named_children(node);
                let name = kids.iter().copied().find(|c| c.kind() == "identifier");
                self.pattern(name, scope);
                let ty = type_name(field(node, "type").or_else(|| kids.iter().copied().find(|c| c.kind() == "type")), self.src);
                self.typed(name, scope, ty);
            }
            _ => {
                let value = field(node, "value").map(|v| v.start_byte());
                for c in named_children(node) {
                    // Types and default expressions are reads, not parameter bindings.
                    if c.kind() != "type" && c.kind() != "type_annotation" && Some(c.start_byte()) != value {
                        self.pattern(Some(c), scope);
                    }
                }
            }
        }
    }

    fn imported(&mut self, node: Node, scope: usize, source: &str, name: &str, local: Node) {
        self.bind(local, scope, Some(source), Some(name));
        if name != "*" {
            self.add(node, name, Some(source), false); // an explicit named import itself depends on the interface
        }
    }

    fn new_scope(&mut self, parent: usize, function: bool) -> usize {
        self.scopes.push(ScopeData { parent: Some(parent), bindings: HashMap::new(), function, class_name: None });
        self.scopes.len() - 1
    }

    fn collect(&mut self, node: Node, parent: usize) {
        let kind = node.kind();
        let key = node.id();
        let mut scope = parent;
        if FUNCTIONS.contains(&kind) || CLASSES.contains(&kind) || TYPE_SCOPES.contains(&kind) {
            let name = field(node, "name");
            scope = self.new_scope(parent, true);
            // Named function expressions bind only inside their own body.
            if let Some(name) = name {
                let target = if matches!(kind, "function_expression" | "generator_function" | "function") { scope } else { parent };
                self.bind(name, target, None, None);
                if CLASSES.contains(&kind) {
                    let n = self.t(name).to_string();
                    if let Some(b) = self.scopes[parent].bindings.get_mut(&n) {
                        b.class = true;
                    }
                    self.scopes[scope].class_name = Some(n);
                }
            }
            let params = field(node, "parameters").or_else(|| field(node, "parameter"));
            self.pattern(params, scope);
        } else if !self.python && matches!(kind, "statement_block" | "for_statement" | "for_in_statement" | "catch_clause") {
            scope = self.new_scope(parent, false);
            if kind == "catch_clause" {
                self.pattern(field(node, "parameter"), scope);
            }
        }
        self.node_scopes.insert(key, scope);
        if !self.python && kind == "import_statement" {
            self.imports.insert(key);
            let source = field(node, "source").map(|s| strip_quotes(self.t(s)).to_string());
            let Some(source) = source.filter(|s| !s.is_empty()) else { return };
            let clause = named_children(node).into_iter().find(|c| c.kind() == "import_clause");
            for c in clause.map(named_children).unwrap_or_default() {
                if c.kind() == "identifier" {
                    self.imported(c, scope, &source, "default", c);
                }
                if c.kind() == "namespace_import" {
                    if let Some(local) = named_children(c).into_iter().next() {
                        self.imported(local, scope, &source, "*", local);
                    }
                }
                if c.kind() == "named_imports" {
                    for s in named_children(c) {
                        if let Some(name) = field(s, "name") {
                            let n = self.t(name).to_string();
                            let local = field(s, "alias").unwrap_or(name);
                            self.imported(name, scope, &source, &n, local);
                        }
                    }
                }
            }
            return;
        }
        if self.python && (kind == "import_statement" || kind == "import_from_statement") {
            self.imports.insert(key);
            let module = field(node, "module_name");
            for c in named_children(node) {
                if c.kind() == "wildcard_import" {
                    if let Some(m) = module {
                        let t = self.t(m).to_string();
                        self.out.stars.push(t);
                    }
                    continue;
                }
                if Some(c.start_byte()) == module.map(|m| m.start_byte()) {
                    continue;
                }
                let name = if c.kind() == "aliased_import" { field(c, "name") } else { Some(c) };
                let local = if c.kind() == "aliased_import" { field(c, "alias") } else { name };
                let (Some(name), Some(local)) = (name, local) else { continue };
                let n = self.t(name).to_string();
                match module {
                    Some(m) => {
                        let mt = self.t(m).to_string();
                        self.imported(name, scope, &mt, &n, local);
                    }
                    None => self.imported(name, scope, &n, "*", local),
                }
            }
            return;
        }
        if !self.python && kind == "export_statement" {
            if let Some(src_node) = field(node, "source") {
                // A re-export: `export { a as b } from './x'`, `export * from './x'`, `export * as ns from './x'`.
                self.imports.insert(key);
                let source = strip_quotes(self.t(src_node)).to_string();
                let kids = named_children(node);
                let clause = kids.iter().copied().find(|c| c.kind() == "export_clause");
                let ns = kids.iter().copied().find(|c| c.kind() == "namespace_export");
                if let Some(clause) = clause {
                    for s in named_children(clause) {
                        let Some(name) = field(s, "name") else { continue };
                        let n = self.t(name).to_string();
                        let exported = field(s, "alias").map(|a| self.t(a).to_string()).unwrap_or_else(|| n.clone());
                        self.out.reexports.push(Reexport { exported, name: n.clone(), source: source.clone() });
                        self.add(name, &n, Some(&source), false);
                    }
                } else if let Some(ns) = ns {
                    let exported = named_children(ns).into_iter().next().map(|x| self.t(x).to_string()).unwrap_or_else(|| "*".into());
                    self.out.reexports.push(Reexport { exported, name: "*".into(), source });
                } else {
                    self.out.reexports.push(Reexport { exported: "*".into(), name: "*".into(), source });
                }
                return;
            }
        }
        if kind == "variable_declarator" {
            let mut target = scope;
            if node.parent().is_some_and(|p| p.kind() == "variable_declaration") {
                while let Some(p) = self.scopes[target].parent {
                    if self.scopes[target].function {
                        break;
                    }
                    target = p;
                }
            }
            let name = field(node, "name");
            let value = field(node, "value");
            // `const m = require('./m')`, `const { a } = require('./m')`; a module named by a variable can't be resolved ('?').
            let call = match value {
                Some(v) if v.kind() == "await_expression" => named_children(v).into_iter().next(),
                v => v,
            };
            let f = call.filter(|c| c.kind() == "call_expression").and_then(|c| field(c, "function"));
            if let (Some(call), Some(_)) = (call, f.filter(|f| self.t(*f) == "require" || f.kind() == "import")) {
                let first = field(call, "arguments").and_then(|a| named_children(a).into_iter().next());
                let source = literal(first, self.src).unwrap_or_else(|| "?".into());
                match name {
                    Some(n) if n.kind() == "identifier" => self.bind(n, target, Some(&source), Some("*")),
                    Some(n) if n.kind() == "object_pattern" => {
                        for p in named_children(n) {
                            if p.kind() == "shorthand_property_identifier_pattern" {
                                let pt = self.t(p).to_string();
                                self.bind(p, target, Some(&source), Some(&pt));
                            } else if p.kind() == "pair_pattern" {
                                let k = field(p, "key");
                                let v = field(p, "value");
                                if let (Some(k), Some(v)) = (k, v.filter(|v| v.kind() == "identifier")) {
                                    let kt = self.t(k).to_string();
                                    self.bind(v, target, Some(&source), Some(&kt));
                                }
                            }
                        }
                    }
                    n => self.pattern(n, target),
                }
            } else {
                self.pattern(name, target);
                let ty = type_name(field(node, "type"), self.src).or_else(|| self.instance_of(value));
                self.typed(name, target, ty);
            }
        }
        if !self.python && kind == "for_in_statement" && field(node, "kind").is_some() {
            self.pattern(field(node, "left"), scope);
        }
        if self.python && matches!(kind, "assignment" | "augmented_assignment" | "for_statement") {
            self.pattern(field(node, "left"), scope);
            if kind == "assignment" {
                let ty = type_name(field(node, "type"), self.src).or_else(|| self.instance_of(field(node, "right")));
                self.typed(field(node, "left"), scope, ty);
            }
        }
        if kind == "enum_declaration" || kind == "type_parameter" {
            if let Some(name) = field(node, "name") {
                self.bind(name, scope, None, None);
            }
        }
        for c in named_children(node) {
            self.collect(c, scope);
        }
        if !self.python && kind == "export_statement" && field(node, "source").is_none() {
            let default = export_default(self.t(node));
            if let Some(decl) = field(node, "declaration") {
                let names: Vec<Option<Node>> = if decl.kind() == "lexical_declaration" || decl.kind() == "variable_declaration" {
                    named_children(decl).into_iter().map(|c| field(c, "name")).filter(|n| n.is_some_and(|n| n.kind() == "identifier")).collect()
                } else {
                    vec![field(decl, "name")]
                };
                for n in names.into_iter().flatten() {
                    let t = self.t(n).to_string();
                    self.out.exports.insert(if default { "default".into() } else { t.clone() }, t);
                }
            }
            if let Some(clause) = named_children(node).into_iter().find(|c| c.kind() == "export_clause") {
                for s in named_children(clause) {
                    if let Some(n) = field(s, "name") {
                        let t = self.t(n).to_string();
                        let k = field(s, "alias").map(|a| self.t(a).to_string()).unwrap_or_else(|| t.clone());
                        self.out.exports.insert(k, t);
                    }
                }
            }
        }
    }

    fn lookup(&self, mut scope: usize, name: &str) -> Option<&Binding> {
        loop {
            if let Some(b) = self.scopes[scope].bindings.get(name) {
                return Some(b);
            }
            scope = self.scopes[scope].parent?;
        }
    }

    fn visit(&mut self, node: Node, inherited: usize) {
        let kind = node.kind();
        let key = node.id();
        let scope = self.node_scopes.get(&key).copied().unwrap_or(inherited);
        if self.imports.contains(&key) || kind == "comment" || kind == "regex" {
            return;
        }
        // Strings may contain executable interpolations; only their parsed identifiers are visited.
        if kind == "member_expression" || kind == "attribute" {
            let object = field(node, "object");
            let property = field(node, if self.python { "attribute" } else { "property" });
            let binding = object.and_then(|o| self.lookup(scope, self.t(o))).cloned();
            if let (Some(b), Some(p)) = (binding.as_ref(), property) {
                let pt = self.t(p);
                if let Some(source) = b.source.as_deref().filter(|s| !s.is_empty()) {
                    // `from pkg import m; m.foo()` and `import * as m from './m'; m.foo()`.
                    if b.name == "*" {
                        self.add(p, pt, Some(source), false);
                    } else {
                        self.add(p, &format!("{}.{}", b.name, pt), Some(source), false);
                        // `from . import m` names the module `.m`, not `..m`.
                        if self.python {
                            let sep = if source.ends_with('.') { "" } else { "." };
                            self.add(p, pt, Some(&format!("{source}{sep}{}", b.name)), false);
                        }
                    }
                } else if let Some(ty) = b.ty.as_deref() {
                    // `w.db` where `w` is known to be a WorkImpl: WorkImpl's member.
                    let cls = self.lookup(scope, ty).cloned();
                    match cls {
                        Some(c) if c.source.as_deref().is_some_and(|s| !s.is_empty()) && c.name != "*" => {
                            self.add(p, &format!("{}.{}", c.name, pt), c.source.as_deref(), false)
                        }
                        Some(c) if c.class => self.add(p, &format!("{ty}.{pt}"), None, false),
                        _ => {}
                    }
                } else if b.class && !b.local {
                    self.add(p, &format!("{}.{}", b.name, pt), None, false);
                } else if self.this_like(object) {
                    self.add_member_of_class(scope, p);
                }
            } else if let Some(p) = property {
                if binding.is_none() && self.this_like(object) {
                    self.add_member_of_class(scope, p);
                }
            }
            if let Some(o) = object {
                self.visit(o, scope);
            }
            return; // ordinary property names aren't free lexical names
        }
        // `f(kind='x')`: the keyword is the callee's parameter's name, not a use of a `kind` in scope; only its value is.
        if kind == "keyword_argument" {
            if let Some(v) = field(node, "value") {
                self.visit(v, scope);
            }
            return;
        }
        if IDENTIFIERS.contains(&kind) && !self.declarations.contains(&node.start_byte()) {
            let t = self.t(node);
            let binding = self.lookup(scope, t).cloned();
            match binding {
                None => self.add(node, t, None, true),
                Some(b) if !b.local && b.name != "*" => self.add(node, &b.name, b.source.as_deref(), false),
                _ => {}
            }
        }
        for c in named_children(node) {
            self.visit(c, scope);
        }
    }

    fn this_like(&self, object: Option<Node>) -> bool {
        object.is_some_and(|o| matches!(self.t(o), "this" | "self" | "cls"))
    }

    fn add_member_of_class(&mut self, scope: usize, p: Node) {
        let mut owner = Some(scope);
        while let Some(o) = owner {
            if let Some(c) = self.scopes[o].class_name.clone() {
                let pt = self.t(p);
                self.add(p, &format!("{c}.{pt}"), None, false);
                return;
            }
            owner = self.scopes[o].parent;
        }
    }
}

/// `/^export\s+default\b/.test(s)`.
fn export_default(s: &str) -> bool {
    let Some(rest) = s.strip_prefix("export") else { return false };
    let trimmed = rest.trim_start_matches(crate::js::is_space);
    if trimmed.len() == rest.len() {
        return false;
    }
    trimmed.strip_prefix("default").is_some_and(|r| !r.starts_with(crate::js::is_word))
}

fn index_references(root: Node, src: &str, lang: Lang) -> ReferenceIndex {
    let mut ix = Indexer {
        src,
        python: lang.is_python(),
        out: ReferenceIndex::default(),
        scopes: vec![ScopeData { parent: None, bindings: HashMap::new(), function: false, class_name: None }],
        node_scopes: HashMap::new(),
        declarations: HashSet::new(),
        imports: HashSet::new(),
    };
    ix.collect(root, GLOBAL);
    ix.visit(root, GLOBAL);
    ix.out
}

/// The repo files a literal import may name, most likely first (packages and absolute JS specifiers: none).
pub fn module_candidates(from: &str, source: &str, lang: Lang) -> Vec<String> {
    if !lang.is_python() {
        if !source.starts_with('.') {
            return Vec::new();
        }
        let base = posix::normalize(&posix::join(&[&posix::dirname(from), source]));
        let stem = strip_js_ext(&base);
        let mut out = vec![base.clone()];
        for ext in [".ts", ".tsx", ".mts", ".cts", ".js", ".jsx", ".mjs", ".cjs"] {
            out.push(format!("{stem}{ext}"));
            out.push(format!("{base}/index{ext}"));
        }
        return out;
    }
    let dots = source.len() - source.trim_start_matches('.').len();
    let module = source[dots..].replace('.', "/");
    if dots > 0 {
        let dir = posix::dirname(from);
        let mut parts: Vec<&str> = vec![&dir];
        parts.extend(std::iter::repeat_n("..", dots - 1));
        parts.push(&module);
        let base = posix::normalize(&posix::join(&parts));
        return vec![format!("{base}.py"), format!("{base}/__init__.py")];
    }
    vec![format!("{module}.py"), format!("{module}/__init__.py")]
}

/// `base.replace(/\.(?:[cm]?[jt]sx?)$/, '')`.
fn strip_js_ext(base: &str) -> &str {
    for ext in ["js", "ts", "jsx", "tsx", "cjs", "mjs", "cts", "mts", "cjsx", "mjsx", "ctsx", "mtsx"] {
        if let Some(stem) = base.strip_suffix(ext).and_then(|s| s.strip_suffix('.')) {
            return stem;
        }
    }
    base
}

/// Match a literal import to a repo file, without guessing by symbol name across modules.
pub fn imported_file(from: &str, source: &str, lang: Lang, candidate: &str) -> bool {
    // Remembered per (file, import, language): a check asks it for every use and every definition file.
    type Candidates = HashMap<(String, String, Lang), Rc<Vec<String>>>;
    thread_local! {
        static CANDIDATES: RefCell<Candidates> = RefCell::new(HashMap::new());
    }
    let key = (from.to_string(), source.to_string(), lang);
    let c = CANDIDATES.with(|m| {
        let mut m = m.borrow_mut();
        if m.len() > 50_000 {
            m.clear();
        }
        m.entry(key).or_insert_with(|| Rc::new(module_candidates(from, source, lang))).clone()
    });
    if !lang.is_python() || source.starts_with('.') {
        return c.iter().any(|x| x == candidate);
    }
    c.iter().any(|p| candidate == p || candidate.ends_with(&format!("/{p}")))
}

// ---------------------------------------------------------------- the resolver

/// Whether a use refers to a symbol: 'yes' it resolves to it; 'no' it resolves elsewhere; 'maybe' mascc can't resolve it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Resolution {
    Yes,
    Maybe,
    No,
}

/// One use of a name in a file. `name` as interface_references has it (`land`, `WorkImpl.db`, `default`, `m.S`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NameUse {
    pub path: String,
    pub line: usize,
    pub name: String,
    /// None: the file's own binding (or a free name); '?': a module mascc can't name.
    pub source: Option<String>,
    pub free: bool,
    /// The identifier's byte offset in the file (call shapes). None for fragments and token matches.
    pub index: Option<usize>,
    /// Set by add_write: the lines of the write it is in, as recorded (Some(None): unknown).
    pub write: Option<Option<Range>>,
}

/// A use with how sure its resolution is (`yes` or `maybe`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedUse {
    pub use_: NameUse,
    pub how: Resolution,
}

impl std::ops::Deref for ResolvedUse {
    type Target = NameUse;
    fn deref(&self) -> &NameUse {
        &self.use_
    }
}

struct FileUses {
    lang: Option<Lang>,
    stars: Vec<String>,
}

/// Which lines of a text `NameRefs::add` takes.
#[derive(Clone, Copy, Debug)]
pub enum Lines<'a> {
    All,
    Set(&'a HashSet<usize>),
    Ranges(&'a [Range]),
}

impl Lines<'_> {
    fn has(&self, l: usize) -> bool {
        match self {
            Lines::All => true,
            Lines::Set(s) => s.contains(&l),
            Lines::Ranges(r) => r.iter().any(|&[a, b]| a <= l && l <= b),
        }
    }
}

/// Options of `NameRefs::add`.
#[derive(Clone, Copy, Debug, Default)]
pub struct AddOpts {
    /// The content is a piece of the file (an edit's new text) without its imports: a free name in it is 'maybe'.
    pub fragment: bool,
    pub line_offset: usize,
    /// Some: record this write range on every use.
    pub write: Option<Option<Range>>,
}

/// A repo file's text by path (None: missing).
pub type Reader = Box<dyn Fn(&str) -> Option<String>>;
type ExportsMemo = HashMap<(u64, Lang, String, String), Option<Vec<String>>>;

/// The uses of names in some code (a work's changed lines, say), resolvable against any symbol. `read(path)`: a repo
/// file's text, to follow a re-export and to map a JS/TS export to its definition.
pub struct NameRefs {
    by_name: IndexMap<String, Vec<(NameUse, Rc<FileUses>)>>,
    /// Uses of imported names: a re-export may rename, so any of them may be the symbol.
    imported: Vec<(NameUse, Rc<FileUses>)>,
    indexes: RefCell<HashMap<String, Option<Rc<ReferenceIndex>>>>,
    exports: RefCell<ExportsMemo>,
    read: Option<Reader>,
}

fn last_part(name: &str) -> &str {
    name.rsplit('.').next().unwrap_or(name)
}

fn texts_key(texts: &[Option<&str>]) -> u64 {
    let mut h = DefaultHasher::new();
    texts.hash(&mut h);
    h.finish()
}

impl NameRefs {
    pub fn new(read: Option<Reader>) -> Self {
        NameRefs { by_name: IndexMap::new(), imported: Vec::new(), indexes: RefCell::default(), exports: RefCell::default(), read }
    }

    /// The uses in one file's `content`, on `lines` only. A file without a parser counts each identifier-like token as
    /// a 'maybe' use.
    pub fn add(&mut self, file: &str, content: &str, lines: Lines, opts: AddOpts) -> &mut Self {
        let lang = lang_for(file);
        let index = lang.filter(|l| can_parse_source(content, *l)).map(|l| cached_references(content, l));
        let f = Rc::new(FileUses { lang, stars: index.as_ref().map(|i| i.stars.clone()).unwrap_or_default() });
        let Some(index) = index else {
            for (i, t) in content.split('\n').enumerate() {
                if !lines.has(i + 1) {
                    continue;
                }
                for tok in ident_tokens(t) {
                    self.push(
                        NameUse { path: file.into(), line: i + 1 + opts.line_offset, name: tok.into(), source: Some("?".into()), free: false, index: None, write: opts.write },
                        &f,
                    );
                }
            }
            return self;
        };
        // A fragment's offsets aren't the file's: its uses carry no index (no call shapes).
        for r in &index.all {
            if lines.has(r.line) {
                self.push(
                    NameUse {
                        path: file.into(),
                        line: r.line + opts.line_offset,
                        name: r.name.clone(),
                        source: r.source.clone(),
                        free: r.free,
                        index: (!opts.fragment).then_some(r.index),
                        write: opts.write,
                    },
                    &f,
                );
            }
        }
        self
    }

    /// The uses in the text a write put in (`inserted`, an edit's new text): on its lines of the file when the file has
    /// it (so its imports resolve them), else as a fragment (at `range`, the write's lines, when known). Without the
    /// text, the file's `range` (all of it when None).
    pub fn add_write(&mut self, file: &str, file_text: Option<&str>, inserted: Option<&str>, range: Option<Range>, within: Option<&[Range]>) -> &mut Self {
        if let (Some(ins), Some(ft)) = (inserted, file_text) {
            if !crate::js::trim(ins).is_empty() {
                if let Some(at) = ft.find(ins) {
                    let start = ft[..at].split('\n').count();
                    let lines: Vec<Range> = match within {
                        Some(w) => w.iter().map(|&[a, b]| [start + a - 1, start + b - 1]).collect(),
                        None => vec![[start, start + ins.split('\n').count() - 1]],
                    };
                    return self.add(file, ft, Lines::Ranges(&lines), AddOpts { write: Some(range), ..Default::default() });
                }
            }
        }
        if let Some(ins) = inserted {
            let lines = within.map(Lines::Ranges).unwrap_or(Lines::All);
            return self.add(file, ins, lines, AddOpts { fragment: true, line_offset: range.map_or(0, |r| r[0] - 1), write: Some(range) });
        }
        if let Some(ft) = file_text {
            let rs = range.map(|r| vec![r]);
            let lines = rs.as_deref().map(Lines::Ranges).unwrap_or(Lines::All);
            return self.add(file, ft, lines, AddOpts { write: Some(range), ..Default::default() });
        }
        self
    }

    fn push(&mut self, u: NameUse, file: &Rc<FileUses>) {
        let key = last_part(&u.name).to_string();
        if u.source.as_deref().is_some_and(|s| s != "?") {
            self.imported.push((u.clone(), file.clone()));
        }
        self.by_name.entry(key).or_default().push((u, file.clone()));
    }

    /// Add another set's uses.
    pub fn merge(&mut self, other: &NameRefs) -> &mut Self {
        for (k, list) in &other.by_name {
            self.by_name.entry(k.clone()).or_default().extend(list.iter().cloned());
        }
        self.imported.extend(other.imported.iter().cloned());
        self
    }

    /// Some use is spelled `name`, whatever it refers to. Not a dependency: for messages and pre-filters only.
    pub fn spells(&self, name: &str) -> bool {
        self.by_name.contains_key(name)
    }

    /// The uses that refer to `qualname` (`land`, `WorkImpl.db`) as `def_file` defines it, with how sure ('yes' or
    /// 'maybe'), sorted by path and line. `def_texts`: versions of the defining file, to map its JS/TS exports.
    pub fn uses(&self, def_file: &str, qualname: &str, def_texts: &[Option<&str>]) -> Vec<ResolvedUse> {
        let key = last_part(qualname);
        let tk = texts_key(def_texts);
        let empty = Vec::new();
        let mut candidates: Vec<&(NameUse, Rc<FileUses>)> = Vec::new();
        candidates.extend(self.by_name.get(key).unwrap_or(&empty));
        candidates.extend(self.by_name.get("default").unwrap_or(&empty));
        if self.read.is_some() {
            candidates.extend(self.imported.iter().filter(|(u, _)| last_part(&u.name) != key && last_part(&u.name) != "default"));
        }
        let mut out = Vec::new();
        for (u, f) in candidates {
            let how = self.resolve(u, f, def_file, qualname, def_texts, tk);
            if how != Resolution::No {
                out.push(ResolvedUse { use_: u.clone(), how });
            }
        }
        out.sort_by(|a, b| utf16_cmp(&a.path, &b.path).then(a.line.cmp(&b.line)));
        out
    }

    /// The symbols of `def_file` (qualnames) that some use resolves to ('yes').
    pub fn names_in(&self, def_file: &str, def_texts: &[Option<&str>]) -> IndexSet<String> {
        let mut out = IndexSet::new();
        self.each_name(def_file, def_texts, |_, q| {
            out.insert(q.to_string());
        });
        out
    }

    /// names_in, per line of the uses: line -> the symbols of `def_file` its uses resolve to.
    pub fn names_by_line(&self, def_file: &str, def_texts: &[Option<&str>]) -> IndexMap<usize, IndexSet<String>> {
        let mut out: IndexMap<usize, IndexSet<String>> = IndexMap::new();
        self.each_name(def_file, def_texts, |u, q| {
            out.entry(u.line).or_default().insert(q.to_string());
        });
        out
    }

    fn each_name(&self, def_file: &str, def_texts: &[Option<&str>], mut found: impl FnMut(&NameUse, &str)) {
        let Some(def_lang) = lang_for(def_file) else { return };
        let tk = texts_key(def_texts);
        for list in self.by_name.values() {
            for (u, f) in list {
                let Some(flang) = f.lang else { continue };
                if u.source.as_deref() == Some("?") {
                    continue;
                }
                let mut parts = u.name.split('.');
                let head = parts.next().unwrap_or("");
                let members: Vec<&str> = parts.collect();
                let mut candidates: IndexSet<String> = IndexSet::new();
                candidates.insert(u.name.clone());
                if u.source.is_some() && !flang.is_python() {
                    for l in self.exported_as(def_file, head, def_lang, def_texts, tk).unwrap_or_default() {
                        let mut v = vec![l.as_str()];
                        v.extend(&members);
                        candidates.insert(v.join("."));
                    }
                }
                for q in &candidates {
                    if self.resolve(u, f, def_file, q, def_texts, tk) == Resolution::Yes {
                        found(u, q);
                    }
                }
            }
        }
    }

    /// The surest way any use refers to the symbol.
    pub fn resolves(&self, def_file: &str, qualname: &str, def_texts: &[Option<&str>]) -> Resolution {
        let u = self.uses(def_file, qualname, def_texts);
        if u.iter().any(|x| x.how == Resolution::Yes) {
            Resolution::Yes
        } else if !u.is_empty() {
            Resolution::Maybe
        } else {
            Resolution::No
        }
    }

    fn resolve(&self, u: &NameUse, f: &FileUses, def_file: &str, qualname: &str, def_texts: &[Option<&str>], tk: u64) -> Resolution {
        if u.source.as_deref() == Some("?") {
            return if last_part(&u.name) == last_part(qualname) { Resolution::Maybe } else { Resolution::No };
        }
        let (Some(lang), Some(def_lang)) = (f.lang, lang_for(def_file)) else { return Resolution::No };
        if lang.is_python() != def_lang.is_python() {
            return Resolution::No;
        }
        let Some(source) = u.source.as_deref() else {
            if u.path == def_file {
                return if u.name == qualname { Resolution::Yes } else { Resolution::No };
            }
            if !u.free || u.name != qualname {
                return Resolution::No;
            }
            // A free name: from a star import (Python), a fragment's unseen import, or a global.
            if f.stars.iter().any(|s| imported_file(&u.path, s, lang, def_file)) {
                return Resolution::Yes;
            }
            return Resolution::Maybe;
        };
        self.via_module(&u.path, source, &u.name, lang, def_file, qualname, def_texts, tk, 0)
    }

    /// `name` imported from `source` in `from`: is it `qualname` of `def_file`? Follows one re-export.
    #[allow(clippy::too_many_arguments)]
    fn via_module(&self, from: &str, source: &str, name: &str, lang: Lang, def_file: &str, qualname: &str, def_texts: &[Option<&str>], tk: u64, depth: usize) -> Resolution {
        if imported_file(from, source, lang, def_file) {
            if lang.is_python() {
                return if name == qualname { Resolution::Yes } else { Resolution::No };
            }
            let mut parts = name.split('.');
            let exported = parts.next().unwrap_or("");
            let members: Vec<&str> = parts.collect();
            let join = |l: &str| {
                let mut v = vec![l];
                v.extend(&members);
                v.join(".")
            };
            return match self.exported_as(def_file, exported, lang, def_texts, tk) {
                None => if join(exported) == qualname { Resolution::Maybe } else { Resolution::No },
                Some(local) => if local.iter().any(|l| join(l) == qualname) { Resolution::Yes } else { Resolution::No },
            };
        }
        if depth >= 1 || self.read.is_none() {
            return Resolution::No;
        }
        let Some(g) = module_candidates(from, source, lang).into_iter().find(|c| self.index(c, lang).is_some()) else { return Resolution::No };
        let Some(idx) = self.index(&g, lang) else { return Resolution::No };
        let mut parts = name.split('.');
        let head = parts.next().unwrap_or("");
        let rest: Vec<&str> = parts.collect();
        let follow = |src: &str, n: &str| {
            let mut v = vec![n];
            v.extend(&rest);
            self.via_module(&g, src, &v.join("."), lang, def_file, qualname, def_texts, tk, depth + 1)
        };
        let mut best = Resolution::No;
        let mut take = |r: Resolution| {
            if r == Resolution::Yes || (r == Resolution::Maybe && best == Resolution::No) {
                best = r;
            }
        };
        if lang.is_python() {
            if let Some(imp) = idx.imports.get(head).filter(|i| i.name != "*") {
                take(follow(&imp.source, &imp.name));
            }
            for s in &idx.stars {
                take(if imported_file(&g, s, lang, def_file) && name == qualname { Resolution::Yes } else { Resolution::No });
            }
            return best;
        }
        for r in &idx.reexports {
            if r.name == "*" && r.exported == "*" {
                // `export * from './x'`: x's name, if x is the defining file; a module mascc can't read may have it too.
                let known = module_candidates(&g, &r.source, lang).iter().any(|c| self.index(c, lang).is_some());
                take(if known { follow(&r.source, head) } else { Resolution::Maybe });
            } else if r.exported == head && r.name != "*" {
                take(follow(&r.source, &r.name));
            }
        }
        if let Some(local) = idx.exports.get(head) {
            if let Some(imp) = idx.imports.get(local).filter(|i| i.name != "*") {
                take(follow(&imp.source, &imp.name));
            }
        }
        best
    }

    /// The local names `def_file` exports as `exported` (None: its text isn't known).
    fn exported_as(&self, def_file: &str, exported: &str, lang: Lang, def_texts: &[Option<&str>], tk: u64) -> Option<Vec<String>> {
        let key = (tk, lang, def_file.to_string(), exported.to_string());
        if let Some(v) = self.exports.borrow().get(&key) {
            return v.clone();
        }
        let v = self.exported_as_once(def_file, exported, lang, def_texts);
        self.exports.borrow_mut().insert(key, v.clone());
        v
    }

    fn exported_as_once(&self, def_file: &str, exported: &str, lang: Lang, def_texts: &[Option<&str>]) -> Option<Vec<String>> {
        let texts: Vec<&str> = def_texts.iter().flatten().copied().collect();
        let indexes: Vec<Rc<ReferenceIndex>> = if !texts.is_empty() {
            texts.iter().map(|t| cached_references(t, lang)).collect()
        } else {
            self.index(def_file, lang).into_iter().collect()
        };
        if indexes.is_empty() {
            return if exported == "default" { None } else { Some(vec![exported.to_string()]) };
        }
        let mut out: IndexSet<String> = indexes.iter().filter_map(|i| i.exports.get(exported).cloned()).collect();
        // Its own re-export is a symbol of the file too, by its exported name.
        if indexes.iter().any(|i| i.reexports.iter().any(|r| r.exported == exported)) {
            out.insert(exported.to_string());
        }
        // Not exported in the versions known: an import names the module explicitly, so the name is taken as its definition's.
        if out.is_empty() && exported != "default" {
            out.insert(exported.to_string());
        }
        Some(out.into_iter().collect())
    }

    fn index(&self, file: &str, lang: Lang) -> Option<Rc<ReferenceIndex>> {
        if let Some(v) = self.indexes.borrow().get(file) {
            return v.clone();
        }
        let text = self.read.as_ref().and_then(|r| r(file));
        let v = text.filter(|t| can_parse_source(t, lang)).map(|t| cached_references(&t, lang));
        self.indexes.borrow_mut().insert(file.to_string(), v.clone());
        v
    }
}

/// `/[A-Za-z_$][\w$]*/g` matches.
fn ident_tokens(s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        if c.is_ascii_alphabetic() || c == b'_' || c == b'$' {
            let start = i;
            while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_' || b[i] == b'$') {
                i += 1;
            }
            out.push(&s[start..i]);
        } else {
            i += 1;
        }
    }
    out
}
