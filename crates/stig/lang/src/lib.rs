//! mascc's language layer: tree-sitter parsing (native), symbols and their
//! signatures, name references, call shapes and callers of a changed definition, symbol-level diffs, the shell-line
//! parser (what a Bash call reads, searches and writes) and tool calls to observed accesses.
//!
//! The access types (AccessRecord, ResourceKey, FileSnap, PreState) are mascc-stig-core's. See crates/stig/lang/README.md.

pub mod callers;
pub mod extract;
pub mod js;
pub mod livesymbols;
pub mod names;
pub mod parse;
/// Diffs and line ranges: mascc-stig-core's (the one copy, shared with mascc-stig-git).
pub use mascc_stig_core::{linediff, patch, ranges};
pub mod references;
pub mod shell;
pub mod symbols;

/// 1-based inclusive line range.
pub type Range = [usize; 2];

pub use parse::{can_parse_source, in_parse_scope, lang_for, memo_parsed, parse_scope, parses_cleanly, symbols_ready, with_parsed_source, Lang, MAX_SYMBOL_SOURCE_BYTES};
pub use references::{cached_references, imported_file, interface_references, module_candidates, NameRefs, NameUse, ReferenceIndex, Resolution};
pub use symbols::{describe_touch, extract_symbols, referenced_names, signature_changes, symbols_touching, CodeSymbol, Facet, SignatureChange, SymbolKind};
