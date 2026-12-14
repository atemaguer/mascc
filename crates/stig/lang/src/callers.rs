//! Callers of a changed definition: the calls of a changed function in one version of a file,
//! matched through imports (never by name alone), and judged by arity, keywords and the use of the value.
//!
//! `uses_peer_form` judges changes that aren't a function's (an interface, a type, a class) with mascc-stig-check's
//! `judge_type_use`: the caller passes it in (`TypeUseJudge`).

use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use tree_sitter::Node;

use crate::js::{has_ident, norm};
use crate::livesymbols::{symbol_diff, ChangeFacet, ChangeKind, Shape, Status, SymbolChange};
use crate::parse::{children, field, lang_for, memo_parsed, named_children, text, Lang};
use crate::references::{Lines, NameRefs, Resolution};

/// A change to a top-level definition that its callers must follow.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CalleeChange {
    /// The file that defines it.
    pub file: String,
    pub name: String,
    /// The old name is gone: removed, or renamed (renamed_to).
    pub removed: bool,
    pub renamed_to: Option<String>,
    /// Removed here because it moved: the work's other file that now defines it the same (set by the caller rule).
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub moved_to: Option<Option<String>>,
    /// Its parameters changed: the new ones (None: they did not change, or mascc can't tell).
    pub params: Option<Vec<String>>,
    /// What it returns changed shape, or its return type changed.
    pub returns: bool,
    /// In words, for messages.
    pub text: String,
    /// The change as symbol_diff found it.
    pub change: SymbolChange,
}

/// The changes among `changes` (one file's symbol_diff) that callers must follow.
pub fn callee_changes(file: &str, changes: &[SymbolChange]) -> Vec<CalleeChange> {
    let mut out = Vec::new();
    for c in changes {
        // Methods are called through objects mascc can't resolve; imports, exports and top-level code have no callers.
        if c.status == Status::Added
            || !c.contract
            || c.qualname.contains('.')
            || matches!(c.kind, ChangeKind::Module | ChangeKind::Import | ChangeKind::Export | ChangeKind::Method)
        {
            continue;
        }
        if c.status == Status::Removed {
            out.push(CalleeChange {
                file: file.into(),
                name: c.name.clone(),
                removed: true,
                renamed_to: c.renamed_to.clone(),
                moved_to: None,
                params: None,
                returns: false,
                text: c.text.clone(),
                change: c.clone(),
            });
            continue;
        }
        if c.kind != ChangeKind::Function {
            continue;
        }
        let before = c.params.as_ref().and_then(|p| p.before.as_ref());
        let after = c.params.as_ref().and_then(|p| p.after.as_ref());
        let params = match (before, after) {
            (Some(b), Some(a)) if b.iter().map(|x| norm(x)).collect::<Vec<_>>().join(",") != a.iter().map(|x| norm(x)).collect::<Vec<_>>().join(",") => Some(a.clone()),
            _ => None,
        };
        let returns = returns_changed(c);
        if params.is_none() && !returns {
            continue;
        }
        out.push(CalleeChange { file: file.into(), name: c.name.clone(), removed: false, renamed_to: None, moved_to: None, params, returns, text: c.text.clone(), change: c.clone() });
    }
    out
}

/// What callers receive changed: its declared return type changed (declared on both sides), or the shape of its
/// return statements changed from one known shape to another.
pub fn returns_changed(c: &SymbolChange) -> bool {
    if let Some(t) = &c.types {
        if let (Some(b), Some(a)) = (&t.before, &t.after) {
            if !b.is_empty() && !a.is_empty() && norm(b) != norm(a) {
                return true;
            }
        }
    }
    let s = c.shapes.as_ref();
    c.facets.contains(&ChangeFacet::Returns) && s.is_some_and(|s| s.before.is_some() && s.after.is_some() && s.before != s.after)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Form {
    /// Fits the new form.
    Ok,
    /// mascc can't tell (not a call, a spread, the value taken apart).
    Unknown,
    /// Uses the value, whose shape changed.
    Returns,
    /// Uses the old form (the old name, or arguments the new parameters don't accept).
    Old,
}

/// One use of a changed definition in a caller's file.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CallSite {
    pub path: String,
    pub line: usize,
    /// The line, trimmed.
    pub text: String,
    pub form: Form,
    /// Why it is old, in a few words ("passes 1 argument, h1 now needs 2").
    pub why: String,
    /// Form returns, and the value is used directly in a way its new shape can't support.
    #[serde(skip_serializing_if = "std::ops::Not::not", default)]
    pub clash: bool,
}

/// The shape of one call.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CallShape {
    pub positional: usize,
    pub keywords: Vec<String>,
    pub splat: bool,
    /// The call's value is used (not a statement of its own).
    pub value_used: bool,
    /// The value is taken apart right away: `f(x)[0]`, `f(x).value`, `a, b = f(x)`.
    pub taken_apart: bool,
    /// The value is an operand of arithmetic or a comparison right away.
    pub numeric: bool,
}

const NUMERIC_OPS: &[&str] = &["+", "-", "*", "/", "//", "%", "**", "@", "<<", ">>", ">>>", "&", "|", "^", "~", "<", ">", "<=", ">=", "==", "!=", "===", "!=="];
const OPERATIONS: &[&str] = &["binary_operator", "binary_expression", "unary_operator", "unary_expression", "comparison_operator"];
const AUGMENTED: &[&str] = &["augmented_assignment", "augmented_assignment_expression"];
const NOT_NUMBERS: &[Shape] = &[Shape::Pair, Shape::Tuple, Shape::Dict, Shape::List, Shape::String, Shape::None];

/// `outer` (a call, with its parentheses) is an operand of `p`, an operation whose operators all need a number.
fn numeric_use(p: Node, outer: Node) -> bool {
    let ops: Vec<&str> = children(p).into_iter().filter(|x| !x.is_named() && x.kind() != "(" && x.kind() != ")").map(|x| x.kind()).collect();
    if AUGMENTED.contains(&p.kind()) {
        // ops[0].slice(0, -1): `+=` → `+`.
        return field(p, "right").map(|r| r.start_byte()) == Some(outer.start_byte())
            && ops.len() == 1
            && NUMERIC_OPS.contains(&drop_last(ops[0]));
    }
    OPERATIONS.contains(&p.kind()) && !ops.is_empty() && ops.iter().all(|op| NUMERIC_OPS.contains(op))
}

fn drop_last(s: &str) -> &str {
    match s.char_indices().next_back() {
        Some((i, _)) => &s[..i],
        None => s,
    }
}

/// The calls of a file, by where the called name starts (the identifier's byte offset, as the reference index has it).
pub fn call_shapes(content: &str, lang: Lang) -> Rc<HashMap<usize, CallShape>> {
    memo_parsed("callShapes", content, lang, shapes_of, HashMap::new)
}

fn shapes_of(root: Node, src: &str) -> HashMap<usize, CallShape> {
    let mut out = HashMap::new();
    let mut stack = vec![root];
    while let Some(n) = stack.pop() {
        if matches!(n.kind(), "call" | "call_expression" | "new_expression") {
            if let Some(shape) = shape_of(n, src) {
                out.insert(shape.0, shape.1);
            }
        }
        let mut kids = named_children(n);
        kids.reverse();
        stack.extend(kids);
    }
    out
}

fn shape_of(n: Node, src: &str) -> Option<(usize, CallShape)> {
    let f = field(n, "function").or_else(|| field(n, "constructor"))?;
    let name_node = match f.kind() {
        "identifier" => Some(f),
        "attribute" => field(f, "attribute"),
        "member_expression" => field(f, "property"),
        _ => None,
    }?;
    let args = field(n, "arguments")?;
    let mut positional = 0;
    let mut splat = false;
    let mut keywords = Vec::new();
    let list = if args.kind() == "generator_expression" { vec![args] } else { named_children(args) };
    for a in list {
        match a.kind() {
            "comment" => {}
            "keyword_argument" => keywords.push(field(a, "name").map(|x| text(x, src).to_string()).unwrap_or_default()),
            "list_splat" | "dictionary_splat" | "spread_element" => splat = true,
            _ => positional += 1,
        }
    }
    let mut outer = n;
    while let Some(p) = outer.parent().filter(|p| matches!(p.kind(), "await" | "await_expression" | "parenthesized_expression")) {
        outer = p;
    }
    let p = outer.parent();
    let value_used = p.is_none_or(|p| p.kind() != "expression_statement");
    let is_object = |field_name: &str| {
        p.and_then(|p| field(p, field_name)).is_some_and(|x| x.start_byte() == outer.start_byte() && x.end_byte() == outer.end_byte())
    };
    let taken_apart = p.is_some_and(|p| {
        (matches!(p.kind(), "subscript" | "subscript_expression") && (is_object("value") || is_object("object")))
            || (matches!(p.kind(), "attribute" | "member_expression") && is_object("object"))
            || (p.kind() == "assignment" && field(p, "left").is_some_and(|l| matches!(l.kind(), "pattern_list" | "tuple_pattern" | "list_pattern")))
            || (p.kind() == "variable_declarator" && field(p, "name").is_some_and(|l| matches!(l.kind(), "array_pattern" | "object_pattern")))
    });
    let numeric = p.is_some_and(|p| !taken_apart && numeric_use(p, outer));
    Some((name_node.start_byte(), CallShape { positional, keywords, splat, value_used, taken_apart, numeric }))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ParamKind {
    Positional,
    Posonly,
    Keyword,
    Varargs,
    Kwargs,
}

struct Param {
    name: String,
    kind: ParamKind,
    required: bool,
}

fn before_any<'a>(s: &'a str, stops: &[char]) -> &'a str {
    s.split(|c| stops.contains(&c)).next().unwrap_or("")
}

fn parse_params(params: &[String], lang: Lang) -> Vec<Param> {
    let mut out: Vec<Param> = Vec::new();
    let mut kw_only = false;
    for raw in params {
        let p = crate::js::trim(raw);
        if p.is_empty() {
            continue;
        }
        if lang.is_python() {
            if p == "/" {
                for q in out.iter_mut() {
                    if q.kind == ParamKind::Positional {
                        q.kind = ParamKind::Posonly;
                    }
                }
                continue;
            }
            if p == "*" {
                kw_only = true;
                continue;
            }
            if let Some(r) = p.strip_prefix("**") {
                out.push(Param { name: crate::js::trim(before_any(r, &[':', '='])).into(), kind: ParamKind::Kwargs, required: false });
                continue;
            }
            if let Some(r) = p.strip_prefix('*') {
                out.push(Param { name: crate::js::trim(before_any(r, &[':', '='])).into(), kind: ParamKind::Varargs, required: false });
                kw_only = true;
                continue;
            }
            let name = crate::js::trim(before_any(p, &[':', '=']));
            out.push(Param { name: name.into(), kind: if kw_only { ParamKind::Keyword } else { ParamKind::Positional }, required: !p.contains('=') });
        } else {
            if let Some(r) = p.strip_prefix("...") {
                out.push(Param { name: crate::js::trim(before_any(r, &[':', '=', '?'])).into(), kind: ParamKind::Varargs, required: false });
                continue;
            }
            let name = crate::js::trim(before_any(p, &[':', '=', '?']));
            if name == "this" {
                continue; // a TypeScript `this` parameter is not an argument
            }
            // !/^[^:=]*\?|=/.test(p): optional when a `?` comes before any `:` or `=`, or there is a default.
            let head = before_any(p, &[':', '=']);
            let optional = p[head.len()..].starts_with('?') || head.contains('?') || p.contains('=');
            out.push(Param { name: name.into(), kind: ParamKind::Positional, required: !optional });
        }
    }
    out
}

fn plural(n: usize, w: &str) -> String {
    format!("{n} {w}{}", if n == 1 { "" } else { "s" })
}

/// Whether a call fits parameters: Some(true/false), or None when it can't be judged (a spread); with why, when not.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Accepts {
    pub ok: Option<bool>,
    pub why: String,
}

/// Does a call fit the parameters? None: it can't be judged (a spread). With why, when it doesn't.
pub fn accepts(params: &[String], positional: usize, keywords: &[String], splat: bool, lang: Lang, name: &str) -> Accepts {
    if splat {
        return Accepts { ok: None, why: String::new() };
    }
    let ps = parse_params(params, lang);
    let slots: Vec<&Param> = ps.iter().filter(|p| matches!(p.kind, ParamKind::Positional | ParamKind::Posonly)).collect();
    let varargs = ps.iter().any(|p| p.kind == ParamKind::Varargs);
    let kwargs = ps.iter().any(|p| p.kind == ParamKind::Kwargs);
    if positional > slots.len() && !varargs {
        let takes = if slots.is_empty() { "none".to_string() } else { format!("at most {}", slots.len()) };
        return Accepts { ok: Some(false), why: format!("passes {}; {name} now takes {takes}", plural(positional, "argument")) };
    }
    let mut covered: HashSet<&str> = slots.iter().take(positional).map(|p| p.name.as_str()).collect();
    for kw in keywords {
        let p = ps.iter().find(|x| x.name == *kw && matches!(x.kind, ParamKind::Positional | ParamKind::Keyword));
        let Some(p) = p else {
            if kwargs {
                continue;
            }
            return Accepts { ok: Some(false), why: format!("passes {kw}=, which {name} no longer has") };
        };
        if covered.contains(kw.as_str()) {
            return Accepts { ok: Some(false), why: format!("passes {kw} twice") };
        }
        covered.insert(&p.name);
    }
    let missing: Vec<&str> = ps
        .iter()
        .filter(|p| p.required && matches!(p.kind, ParamKind::Positional | ParamKind::Posonly | ParamKind::Keyword) && !covered.contains(p.name.as_str()))
        .map(|p| p.name.as_str())
        .collect();
    if !missing.is_empty() {
        return Accepts { ok: Some(false), why: format!("does not pass {}, which {name} now needs", missing.join(", ")) };
    }
    Accepts { ok: Some(true), why: String::new() }
}

fn accepts_call(params: &[String], c: &CallShape, lang: Lang, name: &str) -> Accepts {
    accepts(params, c.positional, &c.keywords, c.splat, lang, name)
}

/// The uses of `change`'s definition in one version of a caller's file, with their form. `def_texts`: versions of the
/// defining file (before and after the change), for JavaScript and TypeScript exports. `lines`: only these lines.
pub fn call_sites(caller_path: &str, content: &str, change: &CalleeChange, def_texts: &[Option<&str>], lines: Option<&HashSet<usize>>) -> Vec<CallSite> {
    let found = uses_of(caller_path, content, &change.file, &change.name, def_texts, lines);
    if found.is_empty() {
        return Vec::new();
    }
    let lang = lang_for(caller_path).unwrap();
    let text: Vec<&str> = content.split('\n').collect();
    let mut by_line: IndexMap<usize, CallSite> = IndexMap::new();
    for (line, call) in found {
        let (form, why, clash) = form_of(call.as_ref(), change, lang);
        let site = CallSite { path: caller_path.into(), line, text: crate::js::trim(text.get(line - 1).copied().unwrap_or("")).into(), form, why, clash };
        match by_line.get(&line) {
            Some(prev) if site.form <= prev.form => {}
            _ => {
                by_line.insert(line, site);
            }
        }
    }
    let mut out: Vec<CallSite> = by_line.into_values().collect();
    out.sort_by_key(|s| s.line);
    out
}

/// Each use of `name`, defined in `def_file`, in a caller's file, with its call when it is one: only uses that resolve
/// to it, never a same-named local or another module's name.
fn uses_of(caller_path: &str, content: &str, def_file: &str, name: &str, def_texts: &[Option<&str>], lines: Option<&HashSet<usize>>) -> Vec<(usize, Option<CallShape>)> {
    let (Some(lang), Some(def_lang)) = (lang_for(caller_path), lang_for(def_file)) else { return Vec::new() };
    if lang.is_python() != def_lang.is_python() || !has_ident(content, name) {
        return Vec::new();
    }
    let mut refs = NameRefs::new(None);
    refs.add(caller_path, content, lines.map_or(Lines::All, Lines::Set), Default::default());
    let matches: Vec<_> = refs.uses(def_file, name, def_texts).into_iter().filter(|u| u.how == Resolution::Yes).collect();
    if matches.is_empty() {
        return Vec::new();
    }
    let calls = call_shapes(content, lang);
    matches.iter().map(|m| (m.line, m.index.and_then(|i| calls.get(&i).cloned()))).collect()
}

/// A work's changed lines in one file: the code a dirty-read check judges.
pub struct WorkLines<'a> {
    pub path: &'a str,
    pub content: &'a str,
    pub lines: &'a HashSet<usize>,
}

/// src/compat.ts's verdict on a use of a changed type (an interface, a class) against the target's and the peer's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TypeUseVerdict {
    Fits,
    Breaks,
    Unknown,
}

/// `judgeTypeUse(defFile, after, before, name, {path, content, line})` from src/compat.ts (mascc-stig-check): None when
/// it can't judge.
pub type TypeUseJudge<'a> = &'a dyn Fn(&str, &str, &str, &str, &str, &str, usize) -> Option<TypeUseVerdict>;

fn is_scalar(s: Option<Shape>) -> bool {
    matches!(s, Some(Shape::Number | Shape::Bool | Shape::None))
}

fn is_apart(s: Option<Shape>) -> bool {
    matches!(s, Some(Shape::Pair | Shape::Tuple | Shape::Dict | Shape::List))
}

/// `/^(?:int|float|bool|number|boolean|None|void)$/`.
fn number_type(t: Option<&str>) -> bool {
    matches!(t.map(crate::js::trim), Some("int" | "float" | "bool" | "number" | "boolean" | "None" | "void"))
}

/// `/^\s*(?:from\s+\S+\s+)?import\b|^\s*export\s.*\bfrom\b/`: an import or re-export line.
fn import_line(t: &str) -> bool {
    use crate::js::{has_word, is_space};
    let s = t.trim_start_matches(is_space);
    let import_at = |s: &str| s.starts_with("import") && !s["import".len()..].starts_with(crate::js::is_word);
    if import_at(s) {
        return true;
    }
    if let Some(r) = s.strip_prefix("from") {
        let r2 = r.trim_start_matches(is_space);
        if r2.len() < r.len() {
            let module_len = r2.find(is_space).unwrap_or(r2.len());
            if module_len > 0 {
                let r3 = &r2[module_len..];
                let r4 = r3.trim_start_matches(is_space);
                if r4.len() < r3.len() && import_at(r4) {
                    return true;
                }
            }
        }
    }
    if let Some(r) = s.strip_prefix("export") {
        if let Some(c) = r.chars().next().filter(|c| is_space(*c)) {
            // `.*` stops at a line terminator.
            let rest = r[c.len_utf8()..].split(['\n', '\r', '\u{2028}', '\u{2029}']).next().unwrap_or("");
            return has_word(rest, "from");
        }
    }
    false
}

/// Which version of a definition a work's code uses (a dirty read): `before` is the target's version of the defining
/// file, `after` a peer's unlanded one. Some(true): some use fits only the peer's. Some(false): every use fits the
/// target's. None: mascc can't tell. `strict` (the resting rule): false only for uses that fit the target's form.
pub fn uses_peer_form(def_file: &str, before: Option<&str>, after: Option<&str>, name: &str, work: &[WorkLines], strict: bool, judge_type_use: TypeUseJudge) -> Option<bool> {
    let lang = lang_for(def_file)?;
    let (before, after) = (before?, after?);
    let changes = callee_changes(def_file, &symbol_diff(before, after, lang).unwrap_or_default());
    let c = changes.into_iter().find(|x| x.name == name || x.renamed_to.as_deref() == Some(name));
    let defs = [Some(before), Some(after)];
    let Some(c) = c else {
        // Not a function's change: an interface, a type, a class (src/compat.ts).
        if name.contains('.') {
            return None;
        }
        let (mut unknown, mut any) = (false, false);
        for w in work {
            let mut seen = HashSet::new();
            for (line, _) in uses_of(w.path, w.content, def_file, name, &defs, Some(w.lines)) {
                if !seen.insert(line) {
                    continue;
                }
                let j = judge_type_use(def_file, after, before, name, w.path, w.content, line)?;
                any = true;
                match j {
                    TypeUseVerdict::Breaks => return Some(true),
                    TypeUseVerdict::Unknown => unknown = true,
                    TypeUseVerdict::Fits => {}
                }
            }
        }
        return if !any || unknown { None } else { Some(false) };
    };
    if c.removed {
        // The old name is the target's form; only the new one (a call of it, or an import of it) is the peer's.
        let Some(to) = c.renamed_to.as_deref() else { return Some(false) };
        return Some(work.iter().any(|w| !uses_of(w.path, w.content, def_file, to, &defs, Some(w.lines)).is_empty()));
    }
    let mut uses = Vec::new();
    for w in work {
        let text: Vec<&str> = w.content.split('\n').collect();
        for (line, call) in uses_of(w.path, w.content, def_file, &c.name, &defs, Some(w.lines)) {
            uses.push((call, lang_for(w.path).unwrap(), text.get(line - 1).copied().unwrap_or("").to_string()));
        }
    }
    if uses.is_empty() {
        return None;
    }
    let mut unknown = false;
    let old_params = c.change.params.as_ref().and_then(|p| p.before.clone());
    let s = c.change.shapes.as_ref();
    let t = c.change.types.as_ref();
    let old_scalar = is_scalar(s.and_then(|s| s.before)) || number_type(t.and_then(|t| t.before.as_deref()));
    let old_apart = is_apart(s.and_then(|s| s.before));
    let new_scalar = is_scalar(s.and_then(|s| s.after)) || number_type(t.and_then(|t| t.after.as_deref()));
    for (call, ulang, text) in &uses {
        let Some(call) = call else {
            if !import_line(text) {
                unknown = true; // passed as a value
            }
            continue;
        };
        if let Some(params) = &c.params {
            match &old_params {
                None => unknown = true,
                Some(old) => {
                    let fits_new = accepts_call(params, call, *ulang, &c.name).ok;
                    let fits_old = accepts_call(old, call, *ulang, &c.name).ok;
                    match (fits_new, fits_old) {
                        (None, _) | (_, None) => unknown = true,
                        (Some(true), Some(false)) => return Some(true),
                        (_, Some(false)) if strict => unknown = true,
                        _ => {}
                    }
                }
            }
        }
        if c.returns && call.value_used {
            if call.taken_apart {
                if old_scalar && !old_apart {
                    return Some(true); // the target's value can't be taken apart
                }
                if !old_apart || strict {
                    unknown = true;
                }
            } else if call.numeric && old_apart && new_scalar {
                return Some(true); // arithmetic on what the target returns as a pair
            } else if strict && call.numeric && !old_scalar {
                unknown = true;
            }
        }
    }
    if unknown {
        None
    } else {
        Some(false)
    }
}

fn form_of(call: Option<&CallShape>, c: &CalleeChange, lang: Lang) -> (Form, String, bool) {
    if c.removed {
        let why = match &c.renamed_to {
            Some(to) => format!("uses the old name {} (now {to})", c.name),
            None => format!("uses {}, which no longer exists", c.name),
        };
        return (Form::Old, why, false);
    }
    let Some(call) = call else { return (Form::Unknown, String::new(), false) }; // not a call: passed as a value, an import
    let mut fits: Option<bool> = None;
    if let Some(params) = &c.params {
        let a = accepts_call(params, call, lang, &c.name);
        if a.ok == Some(false) {
            return (Form::Old, a.why, false);
        }
        fits = a.ok;
    }
    if c.returns {
        if !call.value_used {
            return (Form::Ok, String::new(), false);
        }
        if call.taken_apart {
            return (Form::Unknown, String::new(), false);
        }
        let s = c.change.shapes.as_ref();
        let before = s.and_then(|s| s.before);
        let clash = call.numeric && matches!(before, Some(Shape::Number | Shape::Bool)) && s.and_then(|s| s.after).is_some_and(|a| NOT_NUMBERS.contains(&a));
        return (Form::Returns, format!("uses the value {} returns", c.name), clash);
    }
    if fits == Some(true) {
        (Form::Ok, String::new(), false)
    } else {
        (Form::Unknown, String::new(), false)
    }
}

/// "pkg/m10.py:14, pkg/m11.py:9 (+2 more)"
pub fn site_list(sites: &[(String, usize)], max: usize) -> String {
    let shown: Vec<String> = sites.iter().take(max).map(|(p, l)| format!("{p}:{l}")).collect();
    let shown = shown.join(", ");
    if sites.len() > max {
        format!("{shown} (+{} more)", sites.len() - max)
    } else {
        shown
    }
}

/// What a caller must do, in a few words: "changed what h1 returns (now a pair)".
pub fn change_words(c: &CalleeChange) -> String {
    if c.removed {
        return match (&c.renamed_to, c.moved_to.as_ref().and_then(|m| m.as_ref())) {
            (Some(to), _) => format!("renamed {} to {to}", c.name),
            (None, Some(m)) if !m.is_empty() => format!("moved {} to {m}", c.name),
            _ => format!("removed {}", c.name),
        };
    }
    let shape = c.change.shapes.as_ref().and_then(|s| s.after);
    let mut what = Vec::new();
    if c.params.is_some() {
        what.push(format!("changed the parameters of {}", c.name));
    }
    if c.returns {
        let now = match shape {
            Some(Shape::None) | None => String::new(),
            Some(Shape::Pair) => " (now a pair)".into(),
            Some(Shape::Dict) => " (now a dict)".into(),
            Some(Shape::List) => " (now a list)".into(),
            Some(Shape::Tuple) => " (now a tuple)".into(),
            Some(s) => format!(" (now a {})", s.as_str()),
        };
        what.push(format!("changed what {} returns{now}", c.name));
    }
    what.join(" and ")
}
