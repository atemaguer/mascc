//! mascc-stig-hooks: what the hook captures and what sets capture up. The hook handler for Claude Code and
//! Codex (`hook`, with the Codex adapter in `payload`) and for a host's normalised events (`generic`), the agent hook
//! settings (`settings`), Codex's sandbox block (`codex_sandbox`), workspaces on the store side (`workspace`), shared
//! checkouts and steering (`shared`), a write after prepare (`prepared`), the runner's last landing
//! (`autoland_event`), test runs in shell calls (`green`), the read-only checks of what automation would do
//! (`automation`), a kind's traced accesses joined to a shell call's (`trace`), the files git brought in during a
//! shell call, which are not the work's writes (`brought`), single-flight background work (`coalesce`), and what holds
//! the automatic sync back that the store can't show: a sync's writes, background shells (`background`). Distributed
//! coordination: the host's event log (`log`) and its exchange with other hosts over git refs (`sync`). The language
//! side (pre-state, accesses) is mascc-stig-lang's `extract`; the git side of workspaces is mascc-stig-git's
//! `workspace`.

pub mod automation;
pub mod autoland_event;
pub mod background;
pub mod brought;
pub mod coalesce;
pub mod content;
pub mod codex_sandbox;
pub mod context;
pub mod detached;
pub mod generic;
pub mod green;
pub mod hook;
pub mod idle;
pub mod local_ids;
pub mod log;
pub mod payload;
pub mod prepared;
pub mod remote;
pub mod settings;
pub mod shared;
pub mod sync;
pub mod serve;
pub mod trace;
pub mod workspace;
