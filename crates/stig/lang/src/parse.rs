//! Languages, the tree-sitter parsers (native) and the parse scope.
//!
//! The parsing half of the symbols: `lang_for`, `can_parse_source`, `with_parsed_source`, `parse_scope`,
//! `memo_parsed`, `parses_cleanly`. Parsers live per thread. Native tree-sitter doesn't abort, so symbols are
//! always ready: there is no "init failed" state to fall back from.

use std::any::Any;
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use tree_sitter::{Node, Parser, Tree};

/// A language mascc parses.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Lang {
    Python,
    Typescript,
    Tsx,
    Javascript,
}

impl Lang {
    pub fn as_str(self) -> &'static str {
        match self {
            Lang::Python => "python",
            Lang::Typescript => "typescript",
            Lang::Tsx => "tsx",
            Lang::Javascript => "javascript",
        }
    }

    pub fn is_python(self) -> bool {
        self == Lang::Python
    }

    fn grammar(self) -> tree_sitter::Language {
        match self {
            Lang::Python => tree_sitter_python::LANGUAGE.into(),
            Lang::Typescript => tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
            Lang::Tsx => tree_sitter_typescript::LANGUAGE_TSX.into(),
            Lang::Javascript => tree_sitter_javascript::LANGUAGE.into(),
        }
    }
}

/// The language of a file, by its extension (`path.extname`, lowercased).
pub fn lang_for(file: &str) -> Option<Lang> {
    let base = file.rsplit('/').next().unwrap_or(file);
    // path.extname: the last '.' that is not the first character of the base name.
    let dot = base.rfind('.').filter(|&i| i > 0)?;
    match base[dot..].to_ascii_lowercase().as_str() {
        ".py" | ".pyi" => Some(Lang::Python),
        ".ts" | ".mts" | ".cts" => Some(Lang::Typescript),
        ".tsx" => Some(Lang::Tsx),
        ".js" | ".mjs" | ".cjs" | ".jsx" => Some(Lang::Javascript),
        _ => None,
    }
}

/// Larger sources keep line-level analysis.
pub const MAX_SYMBOL_SOURCE_BYTES: usize = 1024 * 1024;

/// Bounds on what a scope keeps (bytes of source): beyond them the oldest trees are dropped, results cleared.
const SCOPE_TREE_BYTES: usize = 64 * 1024 * 1024;
const SCOPE_RESULT_BYTES: usize = 256 * 1024 * 1024;

/// Symbol analysis is available. Always true for the native build (kept for the TypeScript API's shape).
pub fn symbols_ready() -> bool {
    true
}

/// Whether symbol analysis is available for this source; oversized files use line analysis.
pub fn can_parse_source(content: &str, _lang: Lang) -> bool {
    // UTF-8 bytes are never fewer than UTF-16 units, so the byte bound implies the TypeScript build's length bound.
    content.len() <= MAX_SYMBOL_SOURCE_BYTES
}

type Results = HashMap<String, Rc<dyn Any>>;

#[derive(Default)]
struct Scope {
    trees: HashMap<Lang, IndexMap<String, Tree>>,
    /// Insertion order across languages, for eviction (oldest first).
    order: Vec<(Lang, String)>,
    tree_bytes: usize,
    results: HashMap<(&'static str, Lang), Results>,
    result_bytes: usize,
}

thread_local! {
    static PARSERS: RefCell<HashMap<Lang, Parser>> = RefCell::new(HashMap::new());
    static SCOPE: RefCell<Option<Scope>> = const { RefCell::new(None) };
    static DEPTH: RefCell<usize> = const { RefCell::new(0) };
}

fn parse(content: &str, lang: Lang) -> Option<Tree> {
    PARSERS.with(|p| {
        let mut parsers = p.borrow_mut();
        let parser = parsers.entry(lang).or_insert_with(|| {
            let mut parser = Parser::new();
            parser.set_language(&lang.grammar()).expect("grammar ABI matches the tree-sitter library");
            parser
        });
        parser.parse(content, None)
    })
}

/// Whether a parse scope is open.
pub fn in_parse_scope() -> bool {
    SCOPE.with(|s| s.borrow().is_some())
}

/// Run `f` inside a parse scope: while one is open, each (language, text) is parsed at most once and its tree kept
/// until the outermost scope closes, and analyses memoize what they derive from a text (`memo_parsed`). Scopes nest.
pub fn parse_scope<T>(f: impl FnOnce() -> T) -> T {
    struct Guard;
    impl Drop for Guard {
        fn drop(&mut self) {
            let last = DEPTH.with(|d| {
                let mut d = d.borrow_mut();
                *d -= 1;
                *d == 0
            });
            if last {
                SCOPE.with(|s| s.borrow_mut().take());
            }
        }
    }
    DEPTH.with(|d| {
        let mut d = d.borrow_mut();
        if *d == 0 {
            SCOPE.with(|s| *s.borrow_mut() = Some(Scope::default()));
        }
        *d += 1;
    });
    let _guard = Guard;
    f()
}

fn scoped_tree(content: &str, lang: Lang) -> Option<Tree> {
    let hit = SCOPE.with(|s| s.borrow().as_ref().and_then(|s| s.trees.get(&lang).and_then(|m| m.get(content)).cloned()));
    if hit.is_some() {
        return hit;
    }
    let tree = parse(content, lang)?;
    SCOPE.with(|s| {
        let mut s = s.borrow_mut();
        let Some(s) = s.as_mut() else { return };
        s.trees.entry(lang).or_default().insert(content.to_string(), tree.clone());
        s.order.push((lang, content.to_string()));
        s.tree_bytes += content.len();
        // Oldest first; never the one just parsed.
        let mut drop_n = 0;
        while s.tree_bytes > SCOPE_TREE_BYTES && drop_n + 1 < s.order.len() {
            let (l, text) = &s.order[drop_n];
            if let Some(m) = s.trees.get_mut(l) {
                if m.shift_remove(text).is_some() {
                    s.tree_bytes -= text.len();
                }
            }
            drop_n += 1;
        }
        s.order.drain(..drop_n);
    });
    Some(tree)
}

/// Parse `content` and run `read` on the syntax tree's root (with the source text). Without a parser for it (too
/// large), `fallback`.
pub fn with_parsed_source<T>(content: &str, lang: Lang, read: impl FnOnce(Node, &str) -> T, fallback: T) -> T {
    if !can_parse_source(content, lang) {
        return fallback;
    }
    let tree = if in_parse_scope() { scoped_tree(content, lang) } else { parse(content, lang) };
    match tree {
        Some(t) => read(t.root_node(), content),
        None => fallback,
    }
}

/// `with_parsed_source`, remembered in an open parse scope under `slot` (one per analysis) for this text. Outside a
/// scope, as `with_parsed_source`.
pub fn memo_parsed<T: 'static>(
    slot: &'static str,
    content: &str,
    lang: Lang,
    read: impl FnOnce(Node, &str) -> T,
    fallback: impl FnOnce() -> T,
) -> Rc<T> {
    if !in_parse_scope() || !can_parse_source(content, lang) {
        return Rc::new(with_parsed_source(content, lang, |n, s| Some(read(n, s)), None).unwrap_or_else(fallback));
    }
    let key = (slot, lang);
    let hit = SCOPE.with(|s| {
        s.borrow().as_ref().and_then(|s| s.results.get(&key).and_then(|m| m.get(content)).cloned())
    });
    if let Some(h) = hit {
        if let Ok(v) = h.downcast::<T>() {
            return v;
        }
    }
    let Some(result) = with_parsed_source(content, lang, |n, s| Some(read(n, s)), None) else {
        return Rc::new(fallback());
    };
    let result = Rc::new(result);
    SCOPE.with(|s| {
        let mut s = s.borrow_mut();
        let Some(s) = s.as_mut() else { return };
        if s.result_bytes + content.len() > SCOPE_RESULT_BYTES {
            s.results.clear();
            s.result_bytes = 0;
        }
        s.results.entry(key).or_default().insert(content.to_string(), result.clone() as Rc<dyn Any>);
        s.result_bytes += content.len();
    });
    result
}

/// Whether `content` parses without syntax errors (None when it can't be parsed: too large).
pub fn parses_cleanly(content: &str, lang: Lang) -> Option<bool> {
    with_parsed_source(content, lang, |root, _| Some(!root.has_error()), None)
}

// ---------------------------------------------------------------- node helpers

/// A node's text.
pub(crate) fn text<'s>(n: Node, src: &'s str) -> &'s str {
    &src[n.start_byte()..n.end_byte()]
}

pub(crate) fn named_children<'t>(n: Node<'t>) -> Vec<Node<'t>> {
    let mut c = n.walk();
    n.named_children(&mut c).collect()
}

pub(crate) fn children<'t>(n: Node<'t>) -> Vec<Node<'t>> {
    let mut c = n.walk();
    n.children(&mut c).collect()
}

pub(crate) fn field<'t>(n: Node<'t>, name: &str) -> Option<Node<'t>> {
    n.child_by_field_name(name)
}

/// 1-based first line.
pub(crate) fn line(n: Node) -> usize {
    n.start_position().row + 1
}

/// 1-based last line.
pub(crate) fn end_line(n: Node) -> usize {
    n.end_position().row + 1
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn languages() {
        assert_eq!(lang_for("a/b.PY"), Some(Lang::Python));
        assert_eq!(lang_for("x.d.ts"), Some(Lang::Typescript));
        assert_eq!(lang_for("x.tsx"), Some(Lang::Tsx));
        assert_eq!(lang_for("x.cjs"), Some(Lang::Javascript));
        assert_eq!(lang_for(".py"), None, "a dot file has no extension");
        assert_eq!(lang_for("..py"), Some(Lang::Python));
        assert_eq!(lang_for("Makefile"), None);
    }

    #[test]
    fn scopes_share_trees_and_results() {
        assert!(!in_parse_scope());
        let n = parse_scope(|| {
            assert!(in_parse_scope());
            let a = memo_parsed("t", "x = 1\n", Lang::Python, |r, _| r.named_child_count(), || 0);
            let b = memo_parsed("t", "x = 1\n", Lang::Python, |_, _| 99, || 0);
            parse_scope(|| assert!(in_parse_scope()));
            assert!(in_parse_scope(), "an inner scope keeps the outer open");
            assert!(Rc::ptr_eq(&a, &b));
            *a
        });
        assert_eq!(n, 1);
        assert!(!in_parse_scope());
        assert_eq!(parses_cleanly("def f(:\n", Lang::Python), Some(false));
        assert_eq!(parses_cleanly("const x = 1;\n", Lang::Typescript), Some(true));
        let big = "x".repeat(MAX_SYMBOL_SOURCE_BYTES + 1);
        assert_eq!(parses_cleanly(&big, Lang::Python), None);
    }
}
