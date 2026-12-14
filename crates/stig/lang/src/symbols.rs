//! Symbol-level footprints: definitions split into a signature facet
//! (what callers depend on) and a body facet; the names referenced on some lines; signature changes between versions.

use std::rc::Rc;

use indexmap::IndexSet;
use serde::{Deserialize, Serialize};
use tree_sitter::Node;

use crate::js::norm;
use crate::parse::{end_line, field, line, memo_parsed, named_children, text, with_parsed_source, Lang};
use crate::Range;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SymbolKind {
    Function,
    Class,
    Method,
    Variable,
    Type,
}

impl SymbolKind {
    pub fn as_str(self) -> &'static str {
        match self {
            SymbolKind::Function => "function",
            SymbolKind::Class => "class",
            SymbolKind::Method => "method",
            SymbolKind::Variable => "variable",
            SymbolKind::Type => "type",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Facet {
    Signature,
    Body,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CodeSymbol {
    pub name: String,
    /// Dotted path including enclosing classes, e.g. `Cart.total`.
    pub qualname: String,
    pub kind: SymbolKind,
    /// Whole definition, 1-based inclusive lines (includes decorators).
    pub range: Range,
    /// Lines callers depend on: the header up to the body; the whole statement for variables/types.
    pub signature: Range,
    pub body: Option<Range>,
    /// Whitespace-normalized signature text, for change detection.
    pub signature_text: String,
}

struct Header {
    signature: Range,
    body: Option<Range>,
    text: String,
}

/// `src[start..end]` without the comments of `n` that lie in it: once whitespace is normalized, a trailing comment on
/// the first line of a multi-line signature (`channels=(),  # noqa: A002`) would swallow the parameters after it.
fn text_sans_comments(n: Node, start: usize, end: usize, src: &str) -> String {
    let mut out = String::new();
    let mut at = start;
    let mut stack = vec![n];
    let mut comments = Vec::new();
    while let Some(x) = stack.pop() {
        if x.end_byte() <= start || x.start_byte() >= end {
            continue;
        }
        if x.kind() == "comment" {
            comments.push((x.start_byte().max(start), x.end_byte().min(end)));
            continue;
        }
        stack.extend(named_children(x));
    }
    comments.sort_unstable();
    for (a, b) in comments {
        if a >= at {
            out.push_str(&src[at..a]);
            out.push(' ');
            at = b;
        }
    }
    out.push_str(&src[at..end]);
    out
}

fn header_range(def: Node, outer: Node, body: Option<Node>, src: &str) -> Header {
    let start = line(outer);
    let Some(body) = body else {
        return Header { signature: [start, end_line(outer)], body: None, text: norm(&text_sans_comments(def, def.start_byte(), def.end_byte(), src)) };
    };
    let body_start = line(body);
    let header_end = start.max(if body_start == line(def) { body_start } else { body_start - 1 });
    // From the outermost node (decorators, `export`) to the body start, so changes that affect callers count.
    let head = text_sans_comments(outer, outer.start_byte(), body.start_byte().max(outer.start_byte()), src);
    let mut t = norm(&head);
    if t.ends_with(':') || t.ends_with('{') {
        t.pop();
    }
    let text = crate::js::trim(&t).to_string();
    Header { signature: [start, header_end], body: Some([body_start, end_line(body)]), text }
}

/// The definitions of a file (Python, JavaScript, TypeScript).
pub fn extract_symbols(content: &str, lang: Lang) -> Vec<CodeSymbol> {
    symbols_rc(content, lang).as_ref().clone().unwrap_or_default()
}

/// The definitions, shared within a parse scope; None when the source can't be parsed.
pub(crate) fn symbols_rc(content: &str, lang: Lang) -> Rc<Option<Vec<CodeSymbol>>> {
    memo_parsed("symbols", content, lang, |root, src| Some(symbols_of(root, src, lang)), || None)
}

pub(crate) fn symbols_of(root: Node, src: &str, lang: Lang) -> Vec<CodeSymbol> {
    if lang.is_python() {
        py_symbols(root, src)
    } else {
        js_symbols(root, src)
    }
}

fn py_symbols(root: Node, src: &str) -> Vec<CodeSymbol> {
    let mut out = Vec::new();
    fn visit(node: Node, scope: &[String], in_class: bool, src: &str, out: &mut Vec<CodeSymbol>) {
        for child in named_children(node) {
            let outer = child;
            let def = if child.kind() == "decorated_definition" { field(child, "definition") } else { Some(child) };
            let Some(def) = def else { continue };
            if def.kind() == "function_definition" || def.kind() == "class_definition" {
                let Some(name) = field(def, "name").map(|n| text(n, src).to_string()) else { continue };
                if name.is_empty() {
                    continue;
                }
                let body = field(def, "body");
                let h = header_range(def, outer, body, src);
                let mut path = scope.to_vec();
                path.push(name.clone());
                let class = def.kind() == "class_definition";
                out.push(CodeSymbol {
                    name: name.clone(),
                    qualname: path.join("."),
                    kind: if class { SymbolKind::Class } else if in_class { SymbolKind::Method } else { SymbolKind::Function },
                    range: [line(outer), end_line(outer)],
                    signature: h.signature,
                    body: h.body,
                    signature_text: h.text,
                });
                if class {
                    if let Some(b) = body {
                        visit(b, &path, true, src, out);
                    }
                }
            } else if scope.is_empty() && child.kind() == "expression_statement" {
                // Module-level constants: `RATE = 3`, `X: int = 1`. The whole statement is the "signature".
                let asg = named_children(child).into_iter().next();
                let left = asg.filter(|a| a.kind() == "assignment" || a.kind() == "augmented_assignment").and_then(|a| field(a, "left"));
                if let Some(left) = left.filter(|l| l.kind() == "identifier") {
                    let r = [line(child), end_line(child)];
                    let n = text(left, src).to_string();
                    out.push(CodeSymbol {
                        name: n.clone(),
                        qualname: n,
                        kind: SymbolKind::Variable,
                        range: r,
                        signature: r,
                        body: None,
                        signature_text: norm(text(child, src)),
                    });
                }
            }
        }
    }
    visit(root, &[], false, src, &mut out);
    out
}

fn js_symbols(root: Node, src: &str) -> Vec<CodeSymbol> {
    let mut out: Vec<CodeSymbol> = Vec::new();
    let push = |out: &mut Vec<CodeSymbol>, name: &str, qual: String, kind: SymbolKind, def: Node, outer: Node, body: Option<Node>| {
        let h = header_range(def, outer, body, src);
        out.push(CodeSymbol {
            name: name.to_string(),
            qualname: qual,
            kind,
            range: [line(outer), end_line(outer)],
            signature: h.signature,
            body: h.body,
            signature_text: h.text,
        });
    };
    let scope: Vec<String> = Vec::new();
    let q = |parts: &[&str]| -> String {
        let mut v: Vec<&str> = scope.iter().map(String::as_str).collect();
        v.extend_from_slice(parts);
        v.join(".")
    };
    for child in named_children(root) {
        let outer = child;
        let decl = if child.kind() == "export_statement" {
            field(child, "declaration").or_else(|| named_children(child).into_iter().find(|c| c.kind().ends_with("declaration")))
        } else {
            Some(child)
        };
        let Some(decl) = decl else { continue };
        let name = field(decl, "name").map(|n| text(n, src)).filter(|n| !n.is_empty());
        match decl.kind() {
            "function_declaration" | "generator_function_declaration" => {
                if let Some(name) = name {
                    push(&mut out, name, q(&[name]), SymbolKind::Function, decl, outer, field(decl, "body"));
                }
            }
            "class_declaration" | "abstract_class_declaration" => {
                let Some(name) = name else { continue };
                let body = field(decl, "body");
                push(&mut out, name, q(&[name]), SymbolKind::Class, decl, outer, body);
                for m in body.map(named_children).unwrap_or_default() {
                    let Some(mname) = field(m, "name").map(|n| text(n, src)).filter(|n| !n.is_empty()) else { continue };
                    match m.kind() {
                        "method_definition" | "method_signature" | "abstract_method_signature" => {
                            push(&mut out, mname, q(&[name, mname]), SymbolKind::Method, m, m, field(m, "body"));
                        }
                        "public_field_definition" | "field_definition" => {
                            let r = [line(m), end_line(m)];
                            out.push(CodeSymbol {
                                name: mname.to_string(),
                                qualname: q(&[name, mname]),
                                kind: SymbolKind::Variable,
                                range: r,
                                signature: r,
                                body: None,
                                signature_text: norm(text(m, src)),
                            });
                        }
                        _ => {}
                    }
                }
            }
            "interface_declaration" | "type_alias_declaration" | "enum_declaration" => {
                if let Some(name) = name {
                    let r = [line(outer), end_line(outer)];
                    out.push(CodeSymbol {
                        name: name.to_string(),
                        qualname: q(&[name]),
                        kind: SymbolKind::Type,
                        range: r,
                        signature: r,
                        body: None,
                        signature_text: norm(text(decl, src)),
                    });
                }
            }
            "lexical_declaration" | "variable_declaration" => {
                for d in named_children(decl).into_iter().filter(|c| c.kind() == "variable_declarator") {
                    let Some(vname) = field(d, "name").filter(|n| n.kind() == "identifier") else { continue };
                    let vn = text(vname, src);
                    let value = field(d, "value");
                    if let Some(value) = value.filter(|v| matches!(v.kind(), "arrow_function" | "function_expression" | "function")) {
                        // Expression-bodied arrows: the whole declaration is the signature.
                        let block = field(value, "body").filter(|b| b.kind() == "statement_block");
                        push(&mut out, vn, q(&[vn]), SymbolKind::Function, decl, outer, block);
                    } else if scope.is_empty() {
                        let r = [line(outer), end_line(outer)];
                        out.push(CodeSymbol {
                            name: vn.to_string(),
                            qualname: vn.to_string(),
                            kind: SymbolKind::Variable,
                            range: r,
                            signature: r,
                            body: None,
                            signature_text: norm(text(d, src)),
                        });
                    }
                }
            }
            _ => {}
        }
    }
    out
}

// ---------------------------------------------------------------- queries

/// Names referenced (identifiers) on the given lines: call targets, attribute names, types, plain names.
pub fn referenced_names(content: &str, lang: Lang, ranges: &[Range]) -> IndexSet<String> {
    if ranges.is_empty() {
        return IndexSet::new();
    }
    with_parsed_source(
        content,
        lang,
        |root, src| {
            let mut out = IndexSet::new();
            let in_range = |n: Node| ranges.iter().any(|&[s, e]| line(n) <= e && end_line(n) >= s);
            let mut stack = vec![root];
            while let Some(n) = stack.pop() {
                if !in_range(n) {
                    continue;
                }
                if matches!(n.kind(), "identifier" | "property_identifier" | "type_identifier" | "shorthand_property_identifier") {
                    out.insert(text(n, src).to_string());
                }
                let mut kids = named_children(n);
                kids.reverse();
                stack.extend(kids);
            }
            out
        },
        IndexSet::new(),
    )
}

/// A symbol touched by a range, with the facet(s) touched.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Touch<'a> {
    pub symbol: &'a CodeSymbol,
    pub facets: Vec<Facet>,
}

/// Innermost symbols whose range intersects `r`, with the facet(s) touched.
pub fn symbols_touching(symbols: &[CodeSymbol], r: Range) -> Vec<Touch<'_>> {
    let hits: Vec<&CodeSymbol> = symbols.iter().filter(|s| s.range[0] <= r[1] && r[0] <= s.range[1]).collect();
    // Drop a class when one of its members already explains the hit.
    let inner = hits.iter().filter(|s| {
        !hits.iter().any(|o| {
            !std::ptr::eq(*o, **s) && o.qualname.starts_with(&format!("{}.", s.qualname)) && o.range[0] <= r[1] && r[0] <= o.range[1]
        })
    });
    inner
        .map(|symbol| {
            let mut facets = Vec::new();
            if symbol.signature[0] <= r[1] && r[0] <= symbol.signature[1] {
                facets.push(Facet::Signature);
            }
            if let Some(b) = symbol.body {
                if b[0] <= r[1] && r[0] <= b[1] && !(symbol.signature[0] <= r[0] && r[1] <= symbol.signature[1]) {
                    facets.push(Facet::Body);
                }
            }
            if facets.is_empty() {
                facets.push(Facet::Body);
            }
            Touch { symbol, facets }
        })
        .collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SignatureChangeKind {
    Changed,
    Removed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SignatureChange {
    pub qualname: String,
    pub name: String,
    pub kind: SymbolKind,
    pub change: SignatureChangeKind,
    pub before: String,
    pub after: Option<String>,
    /// Range of the definition in the old version.
    pub old_range: Range,
}

/// Symbols whose signature changed, or which were removed/renamed, between two versions of a file.
pub fn signature_changes(old_content: &str, new_content: &str, lang: Lang) -> Vec<SignatureChange> {
    let before = symbols_rc(old_content, lang);
    let after_symbols = symbols_rc(new_content, lang);
    let (Some(before), Some(after_symbols)) = (before.as_ref(), after_symbols.as_ref()) else { return Vec::new() };
    // A later definition of the same qualname wins, as a Map built in order does.
    let after: std::collections::HashMap<&str, &CodeSymbol> = after_symbols.iter().map(|s| (s.qualname.as_str(), s)).collect();
    let mut out = Vec::new();
    for s in before {
        match after.get(s.qualname.as_str()) {
            None => out.push(SignatureChange {
                qualname: s.qualname.clone(),
                name: s.name.clone(),
                kind: s.kind,
                change: SignatureChangeKind::Removed,
                before: s.signature_text.clone(),
                after: None,
                old_range: s.range,
            }),
            Some(n) if n.signature_text != s.signature_text => out.push(SignatureChange {
                qualname: s.qualname.clone(),
                name: s.name.clone(),
                kind: s.kind,
                change: SignatureChangeKind::Changed,
                before: s.signature_text.clone(),
                after: Some(n.signature_text.clone()),
                old_range: s.range,
            }),
            _ => {}
        }
    }
    out
}

/// "foo (signature)", "Cart.total (body)"
pub fn describe_touch(t: &Touch) -> String {
    let f: Vec<&str> = t.facets.iter().map(|f| if *f == Facet::Signature { "signature" } else { "body" }).collect();
    format!("{} ({})", t.symbol.qualname, f.join("+"))
}
