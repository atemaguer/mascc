//! Whether this process judges by symbols: the hook judges by symbols only for the events that may need them (a
//! PostToolUse while other work is open, or when a sync may be due), and by lines otherwise. Commands and the SDK
//! always judge by symbols.
//!
//! The switch is the hook event's, so it is per thread: a hook event runs on one thread (`mascc serve` gives each its
//! own), and whatever runs on other threads of the process meanwhile (the SDK in the same process, another server's
//! calls) keeps its parsers. A process-wide switch let a hook event on one thread turn them off for an SDK call on
//! another: its stale read came without its symbol.

use std::cell::Cell;

thread_local! {
    static READY: Cell<bool> = const { Cell::new(true) };
}

/// Are the parsers "loaded" on this thread?
pub fn ready() -> bool {
    READY.with(Cell::get)
}

/// The hook: whether this event loads them (on its thread, until it sets them back).
pub fn set_ready(on: bool) {
    READY.with(|r| r.set(on));
}

/// LiveSymbols.usable: a parser reads this file, and the parsers are loaded.
pub fn usable(rel: &str) -> bool {
    ready() && mascc_stig_lang::parse::lang_for(rel).is_some()
}
