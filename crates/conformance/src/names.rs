//! Every user-facing name the conformance harness and the trace tools use: commands, environment variables, finding
//! ids, policy keys and hook output fields. A later rename is a change to this file only.
//!
//! Commands are argv prefixes (`&[&str]`, a command may be two words); build a command line with [`argv!`].

use serde_json::{Map, Value};

/// CLI commands, as argv prefixes.
pub mod cmd {
    pub const SETUP: &[&str] = &["setup"];
    pub const UNINSTALL: &[&str] = &["uninstall"];
    pub const STATUS: &[&str] = &["status"];
    pub const SESSIONS: &[&str] = &["sessions"];
    pub const HOOK: &[&str] = &["hook"];
    pub const LAND: &[&str] = &["land"];
    pub const POLICY: &[&str] = &["policy"];
    /// `mascc worktree new | adopt`: a workspace of kind git-worktree.
    pub const WORKTREE: &[&str] = &["worktree"];
    /// `mascc workspace list | show | remove | prune`.
    pub const WORKSPACE: &[&str] = &["workspace"];
    pub const METRICS: &[&str] = &["metrics"];
    pub const HISTORY: &[&str] = &["history"];
    pub const PEEK: &[&str] = &["diff", "--uncommitted"];
    pub const CHECK: &[&str] = &["check"];
    pub const DONE: &[&str] = &["prepare"];
    pub const DROP: &[&str] = &["abort"];
    /// Oldest first (`log` alone is newest first).
    pub const LOG: &[&str] = &["log", "--reverse"];
    /// The event stream: `--json` is NDJSON, one event per line.
    pub const EVENTS: &[&str] = &["events", "--json"];
    pub const CONTENTION: &[&str] = &["contention"];
    pub const CAPTURE: &[&str] = &["debug", "capture"];
    pub const DAEMON: &[&str] = &["daemon"];
    pub const TEST_STATUS: &[&str] = &["test-status"];
    /// `trace exec [--dir <dir>] -- <command>…` (new 2026-11-25): run a shell command under strace.
    pub const TRACE_EXEC: &[&str] = &["trace", "exec"];
    /// `store path [--dir]` (new in R0)
    pub const STORE_PATH: &[&str] = &["store", "path"];
}

/// Environment variables mascc reads.
pub mod env {
    pub const HOME: &str = "MASCC_HOME";
    pub const AGENT: &str = "MASCC_AGENT";
    /// The person a session works for, as the harness names them (new 2026-11-27).
    pub const OWNER: &str = "MASCC_OWNER";
    pub const TASK: &str = "MASCC_TASK";
    /// The machine (or sandbox) id: with the workspace path, a workspace (spec/store.md §7).
    pub const MACHINE: &str = "MASCC_MACHINE";
    /// The store every repository of the process uses (spec/distributed.md "A store shared by several repositories").
    pub const STORE: &str = "MASCC_STORE";
    /// The store's remote identity, for `mascc sync` (spec/distributed.md §5).
    pub const REMOTE_ID: &str = "MASCC_REMOTE_ID";
    pub const CLI: &str = "MASCC_CLI";
    /// Set by the hook command line mascc installs (`MASCC_HOOK=1 … hook`).
    pub const HOOK_MARKER: &str = "MASCC_HOOK";
    pub const CAPTURE: &str = "MASCC_DEBUG_CAPTURE";
    pub const DAEMON: &str = "MASCC_DAEMON";
    pub const SYNC: &str = "MASCC_SYNC";
    /// How long a hook may already have run and still start a sync, in ms (spec/hooks.md §4).
    pub const HOOK_SPENT_MS: &str = "MASCC_HOOK_SPENT_MS";
    /// How long a sync may take, in ms (spec/hooks.md §4).
    pub const SYNC_BUDGET_MS: &str = "MASCC_SYNC_BUDGET_MS";
    /// mascc's "now" for a hook event or a command, in epoch ms (new in R0; spec/gaps.md U2).
    pub const NOW: &str = "MASCC_NOW";
    /// The harness a hook event comes from, as `hook --agent <kind>` (spec/hooks.md §8; new in R0).
    pub const HARNESS: &str = "MASCC_HARNESS";
    /// Test only: make a sync fail right after its `files`, `ref` or `index` step (spec/hooks.md §7).
    pub const TEST_FAIL_AT: &str = "MASCC_TEST_FAIL_AT";
    /// Test only: `sync`: once a sync has merged, every store write of that hook process fails as on a busy store
    /// (spec/hooks.md §7).
    pub const TEST_BUSY_AFTER: &str = "MASCC_TEST_BUSY_AFTER";
    /// Test only: a sync pauses between its checks and its writes, at most this many ms (spec/hooks.md §7).
    pub const TEST_SYNC_PAUSE_MS: &str = "MASCC_TEST_SYNC_PAUSE_MS";
    /// Test only: `off`: warnings are delivered as before the tiers (spec/hooks.md §7). Every sandbox sets it; the
    /// tests of the tiers unset it.
    pub const TEST_TIERS: &str = "MASCC_TEST_TIERS";
    /// Test only: `off`: no arrival notes (spec/hooks.md §7). Every sandbox sets it; the tests of arrival notes unset it.
    pub const TEST_ARRIVAL: &str = "MASCC_TEST_ARRIVAL";
    /// Test only: `writes`: the pause of `MASCC_TEST_SYNC_PAUSE_MS` is in the sync's writes, once they started;
    /// `delivery`: in the hook, after its sync, before its delivery; `notify`: in `mascc check --warn`, once its reports
    /// are made, before it queues their warnings (spec/hooks.md §7).
    pub const TEST_SYNC_PAUSE_AT: &str = "MASCC_TEST_SYNC_PAUSE_AT";
    /// Test only: hold back what an agent learns about other works until it is this many ms old (spec/hooks.md §7).
    pub const TEST_NEWS_DELAY_MS: &str = "MASCC_TEST_NEWS_DELAY_MS";
    /// Test only: the hook's timeout its own limits are taken from, when longer than 10 s (spec/hooks.md §7).
    pub const TEST_HOOK_TIMEOUT_MS: &str = "MASCC_TEST_HOOK_TIMEOUT_MS";
    /// Test only: a clone publishes its state at most once per this many ms (overrides `workspaces.publish_interval`).
    pub const TEST_PUBLISH_INTERVAL_MS: &str = "MASCC_TEST_PUBLISH_INTERVAL_MS";
    /// Test only: `mascc serve`'s handler of this call (e.g. `Commit`) panics, as a bug would (spec/grpc.md "A call
    /// the server cannot finish").
    pub const TEST_SERVE_PANIC: &str = "MASCC_TEST_SERVE_PANIC";
    /// Test only: the process's log format: it writes and reads that format, as a release of it would
    /// (spec/distributed.md §3 "Versions").
    pub const TEST_LOG_FORMAT: &str = "MASCC_TEST_LOG_FORMAT";
    /// The workspace a hook event is in, by id, when a harness sets it (spec/hooks.md "Which workspace").
    pub const WORKSPACE: &str = "MASCC_WORKSPACE";
    /// The trace directory of a workspace whose shell commands run under `mascc trace exec` (spec/hooks.md §11): traced
    /// access for any kind, until a kind provides it.
    pub const TRACE_DIR: &str = "MASCC_TRACE_DIR";

    /// Every value above, in order.
    pub const ALL: &[&str] = &[
        HOME,
        AGENT,
        TASK,
        CLI,
        HOOK_MARKER,
        CAPTURE,
        DAEMON,
        SYNC,
        HOOK_SPENT_MS,
        SYNC_BUDGET_MS,
        NOW,
        HARNESS,
        TEST_FAIL_AT,
        TEST_SYNC_PAUSE_MS,
        TEST_TIERS,
        TEST_SYNC_PAUSE_AT,
        TEST_NEWS_DELAY_MS,
        TEST_HOOK_TIMEOUT_MS,
        TEST_PUBLISH_INTERVAL_MS,
        TEST_SERVE_PANIC,
        TEST_LOG_FORMAT,
        WORKSPACE,
        STORE,
        REMOTE_ID,
    ];
}

/// Every mascc environment variable, for scrubbing the environment of a test and for recording a trace.
pub fn mascc_env_vars() -> Vec<&'static str> {
    env::ALL.to_vec()
}

/// Other environment variables mascc reads (not its own).
pub const FOREIGN_ENV_VARS: &[&str] = &["HOME", "CODEX_HOME", "CLAUDE_CONFIG_DIR", "NO_COLOR"];

/// Finding kinds, as they appear in `--json` output and the store.
pub mod finding {
    pub const WW: &str = "ww";
    pub const STALE_READ: &str = "stale_read";
    pub const PHANTOM: &str = "phantom";
    pub const DIRTY_READ: &str = "dirty_read";
    pub const OPAQUE: &str = "opaque";
    /// With a direction: 'incoming' (the target changed what the work uses) or 'outgoing' (the work breaks the target's
    /// callers).
    pub const WRITE_SKEW: &str = "write_skew";
    pub const READ_VERSION_MISMATCH: &str = "read_version_mismatch";
    /// With a violation: 'cross_workspace' or 'shared_workspace'.
    pub const ISOLATION_VIOLATION: &str = "isolation_violation";
}

/// Finding kinds a landing can be rejected for because the work used an old version of an interface.
pub const VERSION_FINDINGS: &[&str] =
    &[finding::READ_VERSION_MISMATCH, finding::STALE_READ, finding::WRITE_SKEW, finding::DIRTY_READ];
/// Finding kinds for a change that breaks calls elsewhere.
pub const CALLER_FINDINGS: &[&str] = &[finding::WRITE_SKEW, finding::READ_VERSION_MISMATCH];

/// Policy keys (`.mascc/policy.json` or the state directory's policy.json), as paths.
pub mod policy {
    pub const DEFAULT_ACTION: &[&str] = &["default_action"];
    pub const WARN: &[&str] = &["warn"];
    pub const VALIDATE: &[&str] = &["landing", "validate"];
    /// the finding rules (ESLint-style), and the isolation preset
    pub const RULES: &[&str] = &["rules"];
    pub const ISOLATION: &[&str] = &["isolation"];
    pub const CHECKS: &[&str] = &["landing", "checks"];
    /// landing.reads: 'snapshot' | 'read-committed' | 'read-set'
    pub const READS: &[&str] = &["landing", "reads"];
    /// value of landing.reads that gives stale_read findings
    pub const READS_SNAPSHOT: &str = "snapshot";
    /// the default value of landing.reads
    pub const READS_READ_SET: &str = "read-set";
    /// landing.stale_reads: 'symbol' (default) | 'symbol-strict' | 'lines'
    pub const STALE_READS: &[&str] = &["landing", "stale_reads"];
    /// landing.scope: 'maximal' (default) | 'whole' | 'selective'
    pub const SCOPE: &[&str] = &["landing", "scope"];
    pub const BOUNDARIES: &[&str] = &["automation", "boundaries"];
    pub const LANDING_MODE: &[&str] = &["automation", "landing"];
    pub const SYNC: &[&str] = &["automation", "sync"];
}

/// Build a policy object from (key path, value) pairs: `{"version": 1, …}`.
pub fn policy_json(entries: &[(&[&str], Value)]) -> Value {
    let mut out = Map::new();
    out.insert("version".into(), Value::from(1));
    let mut out = Value::Object(out);
    for (keys, value) in entries {
        let (last, parents) = keys.split_last().expect("a policy key path");
        let mut o = &mut out;
        for k in parents {
            let m = o.as_object_mut().expect("a policy object");
            o = m.entry(k.to_string()).or_insert_with(|| Value::Object(Map::new()));
        }
        o.as_object_mut().expect("a policy object").insert(last.to_string(), value.clone());
    }
    out
}

/// Landing results in `land --json` (`results[].result`), and the exit codes of `land`.
pub mod land {
    pub const LANDED: &str = "landed";
    pub const REJECTED: &str = "rejected";
    pub const DEFERRED: &str = "deferred";
    pub const PARTIAL: &str = "partial";
    pub const WOULD_LAND: &str = "would-land";
    pub mod exit {
        pub const LANDED: i32 = 0;
        pub const REJECTED: i32 = 1;
        pub const USAGE: i32 = 2;
        pub const DEFERRED: i32 = 3;
        pub const PARTIAL: i32 = 4;
        pub const ALL: &[i32] = &[LANDED, REJECTED, USAGE, DEFERRED, PARTIAL];
    }
}

/// The text that starts a warning delivery in a hook's additionalContext.
pub const WARNING_HEADER: &str = "[mascc]";
