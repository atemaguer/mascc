# mascc-stig-lang

This crate turns tool calls into observed file accesses for stig. It parses shell commands and uses tree-sitter for language-specific analysis of source code, including symbols, signatures, call shapes, callers, name references and symbol-level diffs. It runs synchronously in hooks and landing checks without accessing the store or Git.

| Module | Main API |
|---|---|
| `parse` | `Lang`, `lang_for`, `can_parse_source`, `with_parsed_source`, `parse_scope`, `in_parse_scope`, `memo_parsed`, `parses_cleanly` |
| `symbols` | `CodeSymbol`, `extract_symbols`, `referenced_names`, `symbols_touching`, `signature_changes`, `describe_touch` |
| `references` | `ReferenceIndex`, `interface_references`, `cached_references`, `module_candidates`, `imported_file`, `NameRefs` (`add`, `add_write`, `merge`, `spells`, `uses`, `names_in`, `names_by_line`, `resolves`) |
| `livesymbols` | `SymbolChange`, `symbol_diff`, `contracts`, `judge`, `undo`, `inserted_text`, `LiveSymbols` over the `LiveStore` trait |
| `callers` | `CalleeChange`, `callee_changes`, `returns_changed`, `call_shapes`, `accepts`, `call_sites`, `uses_peer_form`, `site_list`, `change_words` |
| `shell` | `lex` (also what `test-status` uses), `analyze_shell`, `parse_search_output` |
| `extract` | `capture_pre`, `watch_files`, `capture_accesses`, `write_targets`, `diff_write`, `snapshot`, `shell_of`, `blob_oid`, `locate` |
| `js` | JavaScript's string semantics (`\s`, `\b`, UTF-16 order, `path.posix`, number printing), so that outputs match the frozen reference outputs (Parity, below) |
| `ranges`, `linediff`, `patch` | re-exports of mascc-stig-core's (the one copy) |

Grammars: tree-sitter 0.27.1, tree-sitter-python 0.25.0, tree-sitter-typescript 0.23.2 (typescript and tsx),
tree-sitter-javascript 0.25.0. These are the versions the reference outputs were made with.

Design notes:
- Offsets (`InterfaceReference::index`, `NameUse::index`, call-shape keys) are byte offsets, not UTF-16 offsets. They
  are only matched against each other.
- Native tree-sitter does not abort on deep syntax, so there is no "parser failed, fall back to lines" state. Sources over 1 MiB still use lines.
- `uses_peer_form` takes the type-use judge as a parameter (`TypeUseJudge`): it belongs to mascc-stig-check (`compat`).
- `LiveSymbols` reads the store through mascc-stig-core's `LiveStore` trait, which mascc-stig-store implements for
  `SqliteStore`. The access types (`AccessRecord`, `ResourceKey`, `FileSnap`, `PreState`) are mascc-stig-core's; `extract`
  re-exports them.
- `NameRefs` remembers export lookups by a hash of the definition texts.

## Parity

The `parity_*` tests compare this crate's outputs exactly with reference outputs, which are stored in
`tests/fixtures/*.json.gz` (inputs and outputs). **These fixtures are frozen.** They were recorded from an earlier
implementation that is no longer in the repository, so nothing regenerates them. Do not edit them by hand. If a change to mascc-stig-lang is meant to
change an output, change the parity test (for example, skip or adjust that case, and say why) instead of the fixture.

The corpus: the TypeScript and Python files of that implementation's sources, the bench workloads
(seeds 1–3, default and long), the conformance scenario's package, 80 small-file pairs from the sources' git history,
synthetic edits of each file's definitions (rename, new parameter, optional parameter, pair or number returned), every
string literal and string array of its shell and automation tests as shell lines, and 37 tool-call
scenarios run in a temporary directory.

The parity tests are heavy in a debug build; `cargo test --release -p mascc-stig-lang` runs them in seconds.
