//! The conflict policy: which action applies when an access to a workspace-relative path conflicts with
//! another open transaction, and every other policy setting. Two optional JSON files, layered in this order:
//!   `<workspaceRoot>/.mascc/policy.json`   committed with the repo
//!   `<state dir>/policy.json`             local, uncommitted, shared by all workspaces
//! Validation and its messages are contract, word for word.

use crate::home::state_dir_for;
use crate::json::{js_number, quote};
use crate::rules::{self, preset, resolve_rules, RuleOptions, RuleOverride, Rules, ISOLATIONS, RULE_IDS, RULE_LEVELS};
use crate::types::Severity;
use regex::Regex;
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};

/// A policy file that can't be read or isn't valid; the message names the file and the JSON path.
#[derive(Debug, Clone, PartialEq)]
pub struct PolicyError(pub String);

impl std::fmt::Display for PolicyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for PolicyError {}

pub const CONFLICT_ACTIONS: &[&str] = &["record", "warn", "deny", "ask"];
pub const SEVERITIES: &[&str] = &["high", "medium", "low", "info"];
pub const MAX_PER_DELIVERY_LIMIT: i64 = 20;
/// Repo policy path relative to the workspace root.
pub const REPO_POLICY_FILE: &str = ".mascc/policy.json";

/// A path rule: workspace-relative globs, and what to do on a conflict there.
#[derive(Debug, Clone, PartialEq)]
pub struct PathRule {
    pub paths: Vec<String>,
    pub on_conflict: Option<&'static str>,
    pub lease_ttl: Option<String>,
}

/// `warn.relevance`: how a live warning's recipients are chosen (spec/policy.md). `auto` (the default): `symbol` for a
/// file a parser reads (Python, TypeScript, JavaScript), `names` for every other text file.
pub const RELEVANCES: &[&str] = &["auto", "symbol", "lines", "names"];

/// How one file's changes are judged for live warnings, under `warn.relevance` (see [`WarnPolicy::mode_for`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Relevance {
    /// Line ranges.
    Lines,
    /// Symbols (a parser reads the file).
    Symbol,
    /// Line ranges near the change and the words on the changed lines (any text file); `parsed`: a parser reads the
    /// file, and drops the cases its structure shows cannot matter.
    Names { parsed: bool },
}

#[derive(Debug, Clone, PartialEq)]
pub struct WarnPolicy {
    pub enabled: bool,
    pub max_per_delivery: i64,
    pub relevance: &'static str,
    pub uncommitted: bool,
    /// `warn.other_users`: what one user's agents see of another user's uncommitted work in warnings and reads:
    /// `all` (its code), `names` (the files and functions, no code) or `none` (nothing: only the landing check sees
    /// it).
    pub other_users: &'static str,
    /// `warn.commands`: whether texts for agents name the read commands (`mascc diff --uncommitted`, `mascc check
    /// --live`, `mascc status --warnings`): `auto` (where the agent can run them), `on` or `off`.
    pub commands: &'static str,
    /// `warn.idle_after`: another work nothing was heard of for this long is idle: warnings about it say so, at most
    /// `low` and at `digest` (spec/store.md §5.4). None (`"off"`): never idle. Default 2 hours.
    pub idle_after_ms: Option<i64>,
    /// `warn.dormant_after`: another work nothing was heard of for this long is dormant: no warning or arrival note
    /// names it until it is active again (spec/store.md §5.4). None (`"off"`): never. Default 24 hours.
    pub dormant_after_ms: Option<i64>,
    /// `warn.reads_fade_after`: a stale read of a file the work only read, whose newest read by the work came this long
    /// before the change was queued, is moot (`moot: faded read`): never delivered (spec/policy.md "Moot"). None
    /// (`"off"`): reads never fade. Default 2 hours.
    pub reads_fade_after_ms: Option<i64>,
}

/// The default of `warn.reads_fade_after`: 2 hours.
pub const DEFAULT_READS_FADE_AFTER_MS: i64 = 2 * 3_600_000;
/// The default of `warn.idle_after`: 2 hours.
pub const DEFAULT_IDLE_AFTER_MS: i64 = 2 * 3_600_000;
/// The default of `warn.dormant_after`: 24 hours.
pub const DEFAULT_DORMANT_AFTER_MS: i64 = 24 * 3_600_000;

impl WarnPolicy {
    /// How a file's changes are judged: `parsed` is whether a parser reads it.
    pub fn mode_for(&self, parsed: bool) -> Relevance {
        match (self.relevance, parsed) {
            ("lines", _) => Relevance::Lines,
            ("symbol", true) | ("auto", true) => Relevance::Symbol,
            ("symbol", false) => Relevance::Lines,
            ("names", p) => Relevance::Names { parsed: p },
            _ => Relevance::Names { parsed: false },
        }
    }

    /// Are pairs judged by symbols for files a parser reads (`auto`, `symbol` and `names`)?
    pub fn uses_symbols(&self) -> bool {
        self.relevance != "lines"
    }
}

/// `signals`: how warnings reach agents (spec/policy.md "signals"), apart from what blocks a landing.
#[derive(Debug, Clone, PartialEq)]
pub struct SignalsPolicy {
    /// `signals.delivery`: a delivery level per finding rule and notice kind (`interrupt`, `digest`, `silent`), the
    /// kinds a policy names. A kind named here is delivered at that level whatever its tier; every other kind goes by
    /// the tiers (`tier`).
    pub delivery: Vec<(&'static str, &'static str)>,
    /// `signals.tier`: a delivery level per tier class ([`TIER_CLASSES`]), the classes a policy names; every other
    /// class has its default level.
    pub tier: Vec<(&'static str, &'static str)>,
    /// `signals.budget`: a ceiling on interruptions per session per hour (0: no ceiling). Past it, warnings that would
    /// interrupt wait for the next natural break, except the exceptions ([`TIER_EXCEPTIONS`]).
    pub budget: i64,
    /// `signals.subscriptions`: what a task or an agent wants to hear about besides its own reads and writes.
    pub subscriptions: Vec<Subscription>,
    /// The delivery levels the policy's `profile` presets, below `delivery` (a kind the policy names wins).
    pub profile_delivery: Vec<(&'static str, &'static str)>,
    /// `signals.sync_digest`: when the target is brought into a workspace (mascc's sync, or the SDK's `sync()`), the
    /// agent gets one digest of what changed that concerns its work, with the envelope of each landed work, delivered
    /// at its next step whatever the delivery levels and `warn.enabled` say.
    pub sync_digest: bool,
    /// `signals.arrival`: at a work's first read or search in a directory, a note (kind `arrival`) on the other open
    /// works that changed files there and the works that landed changes there since it began (spec/hooks.md "Arrival
    /// notes"); never an interruption.
    pub arrival: bool,
    /// `signals.events`: who sees, on the event stream (spec/grpc.md "Events"), what open work read and wrote and the
    /// warnings, syncs and invalidations of it: `all` subscribers, or only its `owners` (and `observers`). The
    /// `isolation` profile presets `owners`.
    pub events: &'static str,
    /// `signals.observers`: users who see every work's attention on the event stream, as its owner does.
    pub observers: Vec<String>,
}

/// One subscription: for the tasks and agents its globs match (all when unset), the paths, names and kinds it names.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Subscription {
    pub task: Option<String>,
    pub agent: Option<String>,
    pub paths: Vec<String>,
    pub names: Vec<String>,
    pub kinds: Vec<String>,
}

/// The values of `signals.events`.
pub const EVENTS_SIGHT: &[&str] = &["all", "owners"];

/// The kinds `signals.delivery` and a subscription's `kinds` name: the finding rules, and the notices.
pub const SIGNAL_KINDS: &[&str] = &["ww", "stale_read", "dirty_read", "write_skew", "read_version_mismatch", "phantom", "isolation_violation", "opaque", "checkpoint", "landing", "refresh", "subscription", "branch", "duplicate"];
/// The delivery levels.
pub const DELIVERY_LEVELS: &[&str] = &["interrupt", "digest", "silent"];
/// The default `signals.budget`: interruptions per session per hour.
pub const DEFAULT_BUDGET: i64 = 12;

/// The tier classes `signals.tier` names, each with its default delivery level (spec/hooks.md "Warning delivery"):
/// what interrupts the agent at its next tool call, what waits for a natural break (the digest: a commit, a passing
/// test run, the end of a turn, or `mascc status --warnings`), and what is only recorded (status, the landing check and
/// the event stream).
pub const TIER_CLASSES: &[(&str, &str)] = &[
    // Interrupt: two works wrote the same lines or file (ww).
    ("ww", "interrupt"),
    // Interrupt, an exception: main changed lines this work changed (the landing check's ww).
    ("landed_over", "interrupt"),
    // Interrupt, an exception: the landing check found what would reject the work's landing now (a finding at level
    // `error`): it can no longer land as it is.
    ("cannot_land", "interrupt"),
    // Interrupt: a change breaks code the work calls, or the work's change breaks another's (write_skew,
    // read_version_mismatch).
    ("breaks", "interrupt"),
    // Interrupt, an exception: a changed signature or a removed name the work's code uses, by parse.
    ("uses", "interrupt"),
    // Interrupt, an exception: mascc's sync into the workspace conflicts or failed, so the work can't land as it is.
    ("sync_conflict", "interrupt"),
    // Interrupt, an exception: the landing was rejected, told to an agent that lands.
    ("landing_rejected", "interrupt"),
    // Interrupt: what a subscription asked for, and checkpoint notes (made at a natural break).
    ("subscription", "interrupt"),
    ("checkpoint", "interrupt"),
    // Interrupt the first time: another agent is in this checkout.
    ("shared_checkout_first", "interrupt"),
    // Interrupt: another open work defines the same new names in the same file, before either landed (`duplicate`):
    // the duplicate is about to be a conflict.
    ("duplicate_same_file", "interrupt"),
    // Digest: a warning about the change of a work nothing was heard of for `warn.idle_after` (spec/store.md §5.4).
    ("idle", "digest"),
    // Digest: stale reads, sync notices, later "another agent is in this checkout", phantoms and the other findings,
    // landing notices to an agent that lands.
    ("stale_read", "digest"),
    ("sync", "digest"),
    ("shared_checkout", "digest"),
    ("phantom", "digest"),
    // Digest: another open work defines the same new names elsewhere, or added the same new lines (`duplicate`).
    ("duplicate", "digest"),
    ("landing", "digest"),
    ("other", "digest"),
    // Record: reads of another workspace by themselves, notices for another role, anything moot at delivery.
    ("cross_workspace", "silent"),
    ("other_role", "silent"),
    ("moot", "silent"),
];

/// The tier classes that are exceptions: they interrupt whatever the ceiling (`signals.budget`) says.
pub const TIER_EXCEPTIONS: &[&str] = &["landed_over", "cannot_land", "uses", "sync_conflict", "landing_rejected"];

/// Test only (`MASCC_TEST_TIERS=off`, spec/hooks.md §7): deliver as before the tiers: every kind at
/// `signals.delivery`'s level (`interrupt` when unset), one message per warning, nothing dropped as moot, no ceiling on
/// interruptions. The conformance suite's sandboxes set it, so that the tests of what a warning says don't depend on
/// when it is delivered; the tests of the tiers unset it.
pub fn tiers_off() -> bool {
    std::env::var("MASCC_TEST_TIERS").is_ok_and(|v| v == "off")
}

/// Test only (`MASCC_TEST_ARRIVAL=off`, spec/hooks.md §7): no arrival notes, whatever `signals.arrival` says. The
/// conformance suite's sandboxes set it, so that the tests of what other warnings say are not about who else works in
/// a directory; the tests of arrival notes unset it.
pub fn arrival_off() -> bool {
    std::env::var("MASCC_TEST_ARRIVAL").is_ok_and(|v| v == "off")
}

/// The names of the tier classes.
pub fn tier_class_names() -> Vec<&'static str> {
    TIER_CLASSES.iter().map(|(c, _)| *c).collect()
}

/// `*` matches any run of characters (a task or agent name).
pub fn name_glob(pattern: &str, name: &str) -> bool {
    let re = format!("^{}$", pattern.split('*').map(regex::escape).collect::<Vec<_>>().join(".*"));
    Regex::new(&re).is_ok_and(|r| r.is_match(name))
}

impl Subscription {
    /// Does it apply to a task (its name) and an agent (its label)?
    pub fn applies(&self, task: Option<&str>, agent: Option<&str>) -> bool {
        let ok = |g: &Option<String>, v: Option<&str>| match g {
            None => true,
            Some(g) => v.is_some_and(|v| name_glob(g, v)),
        };
        ok(&self.task, task) && ok(&self.agent, agent)
    }

    /// Does a workspace-relative path match its `paths`?
    pub fn path_matches(&self, path: &str) -> bool {
        !self.paths.is_empty() && rule_regex(&self.paths).is_match(path.trim_start_matches("./"))
    }

    /// Does one of the words (lower case) match its `names`?
    pub fn name_matches<'a>(&self, words: impl IntoIterator<Item = &'a str>) -> Option<String> {
        let names: Vec<String> = self.names.iter().map(|n| n.to_lowercase()).collect();
        words.into_iter().find(|w| names.iter().any(|n| n == w)).map(str::to_string)
    }

    pub fn to_json(&self) -> Value {
        let mut o = Map::new();
        if let Some(t) = &self.task {
            o.insert("task".into(), json!(t));
        }
        if let Some(a) = &self.agent {
            o.insert("agent".into(), json!(a));
        }
        for (k, v) in [("paths", &self.paths), ("names", &self.names), ("kinds", &self.kinds)] {
            if !v.is_empty() {
                o.insert(k.into(), json!(v));
            }
        }
        Value::Object(o)
    }
}

impl SignalsPolicy {
    /// The delivery level a kind has whatever its tier (`signals.delivery`, then the profile's), or `tier` when the
    /// tiers decide.
    pub fn level(&self, kind: &str) -> &'static str {
        self.delivery.iter().rev().chain(self.profile_delivery.iter().rev()).find(|(k, _)| *k == kind).map(|(_, l)| *l).unwrap_or("tier")
    }

    /// The delivery level of a warning of `kind` in tier class `class`: `signals.delivery.<kind>` when the policy names
    /// it, else `signals.tier.<class>` when the policy names it, else the profile's level for the kind, else the class's
    /// default.
    pub fn resolve(&self, kind: &str, class: &str) -> &'static str {
        if let Some((_, l)) = self.delivery.iter().rev().find(|(k, _)| *k == kind) {
            return l;
        }
        self.tier_level(class).or_else(|| self.profile_delivery.iter().rev().find(|(k, _)| *k == kind).map(|(_, l)| *l)).unwrap_or_else(|| tier_default(class))
    }

    /// The level the policy gives a tier class (`signals.tier.<class>`), if it names it.
    pub fn tier_level(&self, class: &str) -> Option<&'static str> {
        self.tier.iter().rev().find(|(c, _)| *c == class).map(|(_, l)| *l)
    }

    /// Does the policy name a kind's level (`signals.delivery.<kind>`)?
    pub fn names_kind(&self, kind: &str) -> bool {
        self.delivery.iter().any(|(k, _)| *k == kind)
    }
}

/// A tier class's default delivery level (`digest` for a class not in [`TIER_CLASSES`]).
pub fn tier_default(class: &str) -> &'static str {
    TIER_CLASSES.iter().find(|(c, _)| *c == class).map(|(_, l)| *l).unwrap_or("digest")
}

#[derive(Debug, Clone, PartialEq)]
pub struct ContentionPolicy {
    pub max_wait_ms: i64,
    pub starvation_after: i64,
    pub reservation_grace_ms: i64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct GatePolicy {
    pub checks: Vec<String>,
    pub setup: Vec<String>,
    pub validate: bool,
    pub stale_reads: &'static str,
    pub ww: &'static str,
    pub reads: &'static str,
    /// 'preset' | 'policy'
    pub reads_source: &'static str,
    pub scope: &'static str,
    pub strategy: &'static str,
    pub timeout_ms: i64,
    pub accumulate: bool,
    pub warn: bool,
    pub contention: ContentionPolicy,
    /// `landing.conflict_markers`: reject a candidate whose changed files have git's conflict markers.
    pub conflict_markers: bool,
    /// `landing.conflict_markers.exempt`: workspace-relative globs of files that show markers on purpose.
    pub conflict_markers_exempt: Vec<String>,
}

impl GatePolicy {
    /// Is the file exempt from the conflict-marker check?
    pub fn markers_exempt(&self, rel_path: &str) -> bool {
        !self.conflict_markers_exempt.is_empty() && rule_regex(&self.conflict_markers_exempt).is_match(rel_path.trim_start_matches("./"))
    }
}

/// The default of `workspaces.trace_ignore`: what tools make for themselves (bytecode, caches, virtual environments,
/// dependencies, build output), never the work's own files.
pub const DEFAULT_TRACE_IGNORE: &[&str] = &[
    "**/__pycache__/", "*.pyc", "**/.pytest_cache/", "**/.mypy_cache/", "**/.ruff_cache/", "**/.tox/", "**/.venv/", "**/venv/",
    "**/node_modules/", "**/.cache/", "target/",
];

/// The default of `workspaces.publish_interval`: 1 s.
pub const DEFAULT_PUBLISH_INTERVAL_MS: i64 = 1000;

#[derive(Debug, Clone, PartialEq)]
pub struct WorkspacePolicy {
    pub root: Option<String>,
    pub branch_prefix: String,
    pub foreign_base: &'static str,
    pub shared: &'static str,
    /// Globs of files outside the work's workspace whose reads (and searches) are not an `isolation_violation`:
    /// matched against the absolute path, and against the path relative to the main checkout.
    pub allow_reads: Vec<String>,
    /// Globs of files outside the work's workspace whose writes are not an `isolation_violation` (the same matching as
    /// `allow_reads`; a file one may write, one may read too): notes the instructions ask an agent to keep in the main
    /// checkout, for example.
    pub allow_writes: Vec<String>,
    /// `workspaces.publish_interval`: a workspace the coordinator can't read directly (kind `clone`) publishes its
    /// uncommitted state at most once per this many ms (default 1 s: news a few seconds old loses
    /// nothing for tasks of minutes).
    pub publish_interval_ms: i64,
    /// `workspaces.trace_ignore`: workspace-relative globs of files whose traced accesses are not recorded (a kind
    /// with traced access: caches, virtual environments, build output). Files outside the workspace, in `.git`, and
    /// ignored by git are never recorded from a trace.
    pub trace_ignore: Vec<String>,
    /// Rules for the workspaces of one kind (`workspaces.kinds.<kind>`), on top of these: by kind name, in the order
    /// the policy files name them.
    pub kinds: Vec<(String, WorkspacesLayer)>,
}

impl WorkspacePolicy {
    /// The rules for a workspace of `kind`: these, with the kind's own (`workspaces.kinds.<kind>`) on top.
    pub fn for_kind(&self, kind: &str) -> WorkspacePolicy {
        let mut p = WorkspacePolicy { kinds: vec![], ..self.clone() };
        for (k, l) in &self.kinds {
            if k == kind {
                p.apply(l);
            }
        }
        p
    }

    fn apply(&mut self, w: &WorkspacesLayer) {
        if let Some(v) = &w.root {
            self.root = v.clone();
        }
        if let Some(v) = &w.branch_prefix {
            self.branch_prefix = v.clone();
        }
        if let Some(v) = w.foreign_base {
            self.foreign_base = v;
        }
        if let Some(v) = w.shared {
            self.shared = v;
        }
        if let Some(v) = &w.allow_reads {
            self.allow_reads = v.clone();
        }
        if let Some(v) = &w.allow_writes {
            self.allow_writes = v.clone();
        }
        if let Some(v) = w.publish_interval_ms {
            self.publish_interval_ms = v;
        }
        if let Some(v) = &w.trace_ignore {
            self.trace_ignore = v.clone();
        }
    }

    /// Is a traced access of `path` (workspace-relative) left out by `trace_ignore`?
    pub fn trace_ignored(&self, path: &str) -> bool {
        !self.trace_ignore.is_empty() && rule_regex(&self.trace_ignore).is_match(path.trim_start_matches('/'))
    }

    /// Is a read of `path` in the checkout `root` allowed by `allow_reads` (or `allow_writes`)? `main_root`: the main
    /// checkout's root.
    pub fn read_allowed(&self, root: &str, path: &str, main_root: Option<&str>) -> bool {
        globs_allow(&self.allow_reads, root, path, main_root) || globs_allow(&self.allow_writes, root, path, main_root)
    }

    /// Is a write of `path` in the checkout `root` allowed by `allow_writes`? `main_root`: the main checkout's root.
    pub fn write_allowed(&self, root: &str, path: &str, main_root: Option<&str>) -> bool {
        globs_allow(&self.allow_writes, root, path, main_root)
    }
}

/// Does one of `globs` match `path` in the checkout `root`: its absolute path, or (in the main checkout `main_root`)
/// its path relative to the main checkout.
fn globs_allow(globs: &[String], root: &str, path: &str, main_root: Option<&str>) -> bool {
    if globs.is_empty() {
        return false;
    }
    let re = rule_regex(globs);
    let abs = format!("{}/{}", root.trim_end_matches('/'), path.trim_start_matches('/'));
    if re.is_match(abs.trim_start_matches('/')) {
        return true;
    }
    main_root.is_some_and(|m| m.trim_end_matches('/') == root.trim_end_matches('/') && re.is_match(path.trim_start_matches('/')))
}

#[derive(Debug, Clone, PartialEq)]
pub struct AutomationPolicy {
    pub boundaries: &'static str,
    pub landing: &'static str,
    pub ready_check: &'static str,
    pub green: Option<Vec<String>>,
    pub hold_ms: i64,
    pub sync: &'static str,
    /// `automation.lander`: who runs the landing when mascc doesn't: `agent` (the agent is told to run
    /// `mascc land`) or `harness` (the harness lands: the agent is never told to land or to commit, and "ready to
    /// land" is an event for the harness).
    pub lander: &'static str,
    /// `automation.owners.<owner>`: settings for the work of one owner (the person a harness names for its sessions:
    /// `begin({ owner })`, `MASCC_OWNER`; over TCP, the token's user), on top of these, in the order the policy files
    /// name them. The owner of a workspace's work is the workspace's user ([`AutomationPolicy::for_owner`]).
    pub owners: Vec<(String, AutomationLayer)>,
}

impl AutomationPolicy {
    /// The settings for the work of `owner`: these, with the owner's own (`automation.owners.<owner>`) on top.
    pub fn for_owner(&self, owner: Option<&str>) -> AutomationPolicy {
        let mut p = AutomationPolicy { owners: vec![], ..self.clone() };
        let Some(owner) = owner.map(str::trim).filter(|o| !o.is_empty()) else { return p };
        for (k, l) in &self.owners {
            if k == owner {
                p.apply(l);
            }
        }
        p
    }

    fn apply(&mut self, a: &AutomationLayer) {
        if let Some(v) = a.boundaries {
            self.boundaries = v;
        }
        if let Some(v) = a.landing {
            self.landing = v;
        }
        if let Some(v) = a.ready_check {
            self.ready_check = v;
        }
        if let Some(v) = &a.green {
            self.green = v.clone();
        }
        if let Some(v) = a.hold_ms {
            self.hold_ms = v;
        }
        if let Some(v) = a.sync {
            self.sync = v;
        }
        if let Some(v) = a.lander {
            self.lander = v;
        }
    }
}

/// The default of `branches.fetch_interval`: 5 minutes.
pub const DEFAULT_BRANCH_FETCH_INTERVAL_MS: i64 = 5 * 60_000;

/// The default of `branches.dormant_after`: 14 days.
pub const DEFAULT_BRANCH_DORMANT_AFTER_MS: i64 = 14 * 24 * 3_600_000;
/// The values of `branches.pull_requests`: where mascc learns that a branch has an open pull request.
pub const PULL_REQUEST_SOURCES: &[&str] = &["off", "gh"];

/// `branches.*`: how this machine's branch coordinates with the other branches of the shared remote.
#[derive(Debug, Clone, PartialEq)]
pub struct BranchesPolicy {
    /// `branches.remote`: the shared remote (default `origin`).
    pub remote: String,
    /// `branches.target`: the branch the branches land into (default: `main` if the remote or this repository has it,
    /// else `master`). Not the inner level's `target`.
    pub target: Option<String>,
    /// `branches.fetch_interval`: how often the background runner fetches the other branches' summaries; 0: never
    /// (`"off"`).
    pub fetch_interval_ms: i64,
    /// `branches.publish`: globs of branch names that are sources (they publish a summary) without a command.
    pub publish: Vec<String>,
    /// `branches.private`: globs of branch names that never publish (they beat `publish`).
    pub private: Vec<String>,
    /// `branches.dormant_after`: a source whose summary has not moved for this long gives no news; 0: never (`"off"`).
    pub dormant_after_ms: i64,
    /// `branches.pull_requests`: `off` (default), or `gh` (ask the GitHub CLI, with its own login, whether a pull
    /// request into the target is open).
    pub pull_requests: &'static str,
}

/// The default of `sync.interval`: 2 s.
pub const DEFAULT_SYNC_INTERVAL_MS: i64 = 2_000;
/// The default of `sync.idle_interval`: 10 s.
pub const DEFAULT_SYNC_IDLE_INTERVAL_MS: i64 = 10_000;
/// The values of `sync.transport`.
pub const SYNC_TRANSPORTS: &[&str] = &["off", "git", "command"];
/// The values of `sync.content` (spec/distributed.md §7), least restrictive first.
pub const SYNC_CONTENTS: &[&str] = &["full", "metadata"];
/// `sync.content: full`: work-in-progress commits travel, so other hosts judge a work from its text.
pub const CONTENT_FULL: &str = "full";
/// `sync.content: metadata`: no file content leaves the host; other hosts judge a work by its lines, blob ids and the
/// symbol lists its host computed.
pub const CONTENT_METADATA: &str = "metadata";

/// The stricter of two content policies (`metadata` beats `full`): a policy can only be tightened.
pub fn stricter_content(a: &'static str, b: &'static str) -> &'static str {
    if a == CONTENT_METADATA || b == CONTENT_METADATA {
        CONTENT_METADATA
    } else {
        CONTENT_FULL
    }
}

/// A content policy given by name (`--content`, `MASCC_SYNC_CONTENT`), checked.
pub fn parse_content(v: &str, what: &str) -> Result<&'static str, String> {
    match v.trim() {
        "full" => Ok(CONTENT_FULL),
        "metadata" => Ok(CONTENT_METADATA),
        other => Err(format!("{what}: expected full or metadata, got {other:?}")),
    }
}

/// `MASCC_SYNC_CONTENT` of this process, checked (None: unset or empty).
pub fn env_content() -> Result<Option<&'static str>, String> {
    match std::env::var("MASCC_SYNC_CONTENT") {
        Ok(v) if !v.trim().is_empty() => parse_content(&v, "MASCC_SYNC_CONTENT").map(Some),
        _ => Ok(None),
    }
}

/// `sync.*`: distributed coordination over the shared remote (spec/distributed.md §5).
#[derive(Debug, Clone, PartialEq)]
pub struct SyncPolicy {
    /// `sync.transport`: `off` (the default: no push at the end of a turn, a prepare or a landing; `mascc sync` still
    /// runs over git when asked), `git` (the repository's remote and credentials) or `command` (`sync.command`).
    pub transport: &'static str,
    /// `sync.command`: the host's program for `command`: run as `<command> fetch|push <git dir> <refspec>…`.
    pub command: Option<String>,
    /// `sync.remote`: the remote the refs go to and come from (a remote's name or a URL; default `origin`).
    pub remote: String,
    /// `sync.interval`: the daemon's exchange interval (default 2 s).
    pub interval_ms: i64,
    /// `sync.idle_interval`: the daemon's interval while it has nothing new to push (default 10 s).
    pub idle_interval_ms: i64,
    /// `sync.content`: `full` (the default) or `metadata` (no file content leaves the host). The repository's policy
    /// can only tighten what the host chose (`MASCC_SYNC_CONTENT`, `--content`): its layers never loosen it either.
    pub content: &'static str,
}

/// Does the branch-name glob `pattern` match `name`? `*` and `?` within one segment (between `/`), `**` as a whole
/// segment any number of segments, a trailing `/` everything under it. The whole name must match.
pub fn branch_glob(pattern: &str, name: &str) -> bool {
    // A leading `/` makes glob_source anchor the pattern at the start (no "any depth" for a name without `/`).
    let src = glob_source(&format!("/{}", pattern.trim_start_matches('/')));
    Regex::new(&format!("^{src}$")).is_ok_and(|r| r.is_match(name))
}

/// The default of `lease.abandon_attached_after`: 24 hours.
pub const DEFAULT_ABANDON_ATTACHED_MS: i64 = 24 * 3_600_000;

/// The effective policy (src/types.ts Policy).
#[derive(Debug, Clone, PartialEq)]
pub struct Policy {
    pub target: Option<String>,
    pub warn: WarnPolicy,
    pub signals: SignalsPolicy,
    pub default_action: &'static str,
    pub lease_ttl_ms: i64,
    /// `lease.unreachable`: what a `deny` or `ask` path rule does on a machine whose coordinator does not answer, so
    /// that the write lock can't be checked: `allow` (the default: the write goes ahead and the agent is told), `ask`
    /// or `deny`.
    pub lease_unreachable: &'static str,
    /// `lease.abandon_attached_after`: an open work of an attached workspace (a directory its host manages) with no
    /// event and no attach for this long is aborted by mascc (its host may never say that it ended); None (`"off"`):
    /// never. Default 24 hours.
    pub lease_abandon_attached_ms: Option<i64>,
    pub path_rules: Vec<PathRule>,
    pub isolation: &'static str,
    pub rules: Rules,
    /// The policy's own `rules` entries, in the order the files first named them.
    pub rule_overrides: Vec<(&'static str, RuleOverride)>,
    pub landing: GatePolicy,
    pub workspaces: WorkspacePolicy,
    pub automation: AutomationPolicy,
    /// `branches`: the outer level, coordination between branches through the shared remote.
    pub branches: BranchesPolicy,
    /// `sync`: distributed coordination over the shared remote.
    pub sync: SyncPolicy,
    /// The file(s) the policy was loaded from, joined by " + "; None = built-in defaults.
    pub source: Option<String>,
    /// `profile`: `awareness` (the defaults) or `isolation`, a named preset of the keys in
    /// [`PROFILE_KEYS`]; a key a policy file sets itself wins over the preset.
    pub profile: &'static str,
    /// The keys whose value is the profile's (not a default's, not a file's), for `mascc policy show`.
    pub from_profile: Vec<String>,
    /// The preset keys a policy layer set itself (they win over any profile).
    pub explicit: Vec<&'static str>,
}

/// The effective action for a path.
#[derive(Debug, Clone, PartialEq)]
pub struct EffectiveRule {
    pub action: &'static str,
    pub lease_ttl_ms: i64,
    /// Index into path_rules of the deciding rule (last match wins), or None for the default.
    pub rule_index: Option<usize>,
}

pub fn default_policy() -> Policy {
    Policy {
        target: None,
        warn: WarnPolicy { enabled: true, max_per_delivery: 5, relevance: "auto", uncommitted: true, other_users: "all", commands: "auto", idle_after_ms: Some(DEFAULT_IDLE_AFTER_MS), dormant_after_ms: Some(DEFAULT_DORMANT_AFTER_MS), reads_fade_after_ms: Some(DEFAULT_READS_FADE_AFTER_MS) },
        signals: SignalsPolicy { delivery: vec![], tier: vec![], budget: DEFAULT_BUDGET, subscriptions: vec![], profile_delivery: vec![], sync_digest: false, arrival: true, events: "all", observers: vec![] },
        default_action: "warn",
        lease_ttl_ms: 30 * 60_000,
        lease_unreachable: "allow",
        lease_abandon_attached_ms: Some(DEFAULT_ABANDON_ATTACHED_MS),
        path_rules: vec![],
        isolation: rules::DEFAULT_ISOLATION,
        rules: resolve_rules(rules::DEFAULT_ISOLATION, &[]),
        rule_overrides: vec![],
        landing: GatePolicy {
            checks: vec![],
            setup: vec![],
            validate: true,
            stale_reads: "symbol",
            ww: "symbol",
            reads: preset(rules::DEFAULT_ISOLATION).reads,
            reads_source: "preset",
            scope: "maximal",
            strategy: "merge",
            timeout_ms: 10 * 60_000,
            accumulate: true,
            warn: true,
            contention: ContentionPolicy { max_wait_ms: 10 * 60_000, starvation_after: 0, reservation_grace_ms: 5 * 60_000 },
            conflict_markers: true,
            conflict_markers_exempt: vec![],
        },
        workspaces: WorkspacePolicy { root: None, branch_prefix: "mascc/".into(), foreign_base: "reject", shared: "warn", allow_reads: vec![], allow_writes: vec![], publish_interval_ms: DEFAULT_PUBLISH_INTERVAL_MS, trace_ignore: DEFAULT_TRACE_IGNORE.iter().map(|s| s.to_string()).collect(), kinds: vec![] },
        automation: AutomationPolicy { boundaries: "assisted", landing: "on-done", ready_check: "validate", green: None, hold_ms: 0, sync: "auto", lander: "agent", owners: vec![] },
        branches: BranchesPolicy {
            remote: "origin".into(),
            target: None,
            fetch_interval_ms: DEFAULT_BRANCH_FETCH_INTERVAL_MS,
            publish: vec![],
            private: vec![],
            dormant_after_ms: DEFAULT_BRANCH_DORMANT_AFTER_MS,
            pull_requests: "off",
        },
        sync: SyncPolicy { transport: "off", command: None, remote: "origin".into(), interval_ms: DEFAULT_SYNC_INTERVAL_MS, idle_interval_ms: DEFAULT_SYNC_IDLE_INTERVAL_MS, content: CONTENT_FULL },
        source: None,
        profile: "awareness",
        from_profile: vec![],
        explicit: vec![],
    }
}

impl Policy {
    /// This policy at another isolation level (one of [`ISOLATIONS`]): its rules resolved for that level (the policy's
    /// own `rules` entries still on top), and `landing.reads` the level's unless the policy set it. Work keeps the
    /// isolation level it began under when the policy changes while it runs (docs/configuration.md "Changing the
    /// policy while mascc runs").
    pub fn at_isolation(&self, isolation: &str) -> Policy {
        let Some(level) = rules::ISOLATIONS.iter().copied().find(|l| *l == isolation) else { return self.clone() };
        let mut p = self.clone();
        p.isolation = level;
        p.rules = resolve_rules(level, &p.rule_overrides);
        if p.landing.reads_source == "preset" {
            p.landing.reads = preset(level).reads;
        }
        p
    }

    /// `JSON.stringify(policy)`'s object, key for key in the TypeScript build's order (`policy --json`).
    pub fn to_json(&self) -> Value {
        let mut o = Map::new();
        o.insert("version".into(), json!(1));
        o.insert(
            "warn".into(),
            json!({"enabled": self.warn.enabled, "max_per_delivery": self.warn.max_per_delivery, "relevance": self.warn.relevance, "uncommitted": self.warn.uncommitted, "other_users": self.warn.other_users, "commands": self.warn.commands, "idle_after_ms": self.warn.idle_after_ms, "dormant_after_ms": self.warn.dormant_after_ms, "reads_fade_after_ms": self.warn.reads_fade_after_ms}),
        );
        o.insert(
            "signals".into(),
            json!({
                "delivery": Value::Object(SIGNAL_KINDS.iter().map(|k| (k.to_string(), json!(self.signals.level(k)))).collect()),
                "tier": Value::Object(TIER_CLASSES.iter().map(|(c, d)| (c.to_string(), json!(self.signals.tier_level(c).unwrap_or(d)))).collect()),
                "budget": self.signals.budget,
                "subscriptions": self.signals.subscriptions.iter().map(Subscription::to_json).collect::<Vec<_>>(),
                "sync_digest": self.signals.sync_digest,
                "arrival": self.signals.arrival,
                "events": self.signals.events,
                "observers": self.signals.observers,
            }),
        );
        o.insert("default_action".into(), json!(self.default_action));
        o.insert("lease".into(), json!({"ttl_ms": self.lease_ttl_ms, "unreachable": self.lease_unreachable, "abandon_attached_after_ms": self.lease_abandon_attached_ms}));
        o.insert(
            "path_rules".into(),
            Value::Array(
                self.path_rules
                    .iter()
                    .map(|r| {
                        let mut m = Map::new();
                        m.insert("paths".into(), json!(r.paths));
                        if let Some(a) = r.on_conflict {
                            m.insert("on_conflict".into(), json!(a));
                        }
                        if let Some(t) = &r.lease_ttl {
                            m.insert("lease_ttl".into(), json!(t));
                        }
                        Value::Object(m)
                    })
                    .collect(),
            ),
        );
        o.insert("isolation".into(), json!(self.isolation));
        o.insert("rules".into(), self.rules.to_json());
        o.insert("rule_overrides".into(), Value::Object(self.rule_overrides.iter().map(|(k, v)| (k.to_string(), v.to_json())).collect()));
        let g = &self.landing;
        o.insert(
            "landing".into(),
            json!({
                "checks": g.checks, "setup": g.setup, "validate": g.validate, "stale_reads": g.stale_reads, "ww": g.ww, "reads": g.reads,
                "reads_source": g.reads_source, "scope": g.scope, "strategy": g.strategy, "timeout_ms": g.timeout_ms, "accumulate": g.accumulate,
                "warn": g.warn,
                "contention": {"max_wait_ms": g.contention.max_wait_ms, "starvation_after": g.contention.starvation_after, "reservation_grace_ms": g.contention.reservation_grace_ms},
                "conflict_markers": {"check": g.conflict_markers, "exempt": g.conflict_markers_exempt},
            }),
        );
        let w = &self.workspaces;
        let mut wo = json!({"root": w.root, "branch_prefix": w.branch_prefix, "foreign_base": w.foreign_base, "shared": w.shared, "allow_reads": w.allow_reads, "allow_writes": w.allow_writes, "publish_interval_ms": w.publish_interval_ms, "trace_ignore": w.trace_ignore});
        if !w.kinds.is_empty() {
            let mut kinds = Map::new();
            for (k, _) in &w.kinds {
                let e = w.for_kind(k);
                kinds.insert(k.clone(), json!({"root": e.root, "branch_prefix": e.branch_prefix, "foreign_base": e.foreign_base, "shared": e.shared, "allow_reads": e.allow_reads, "allow_writes": e.allow_writes, "publish_interval_ms": e.publish_interval_ms, "trace_ignore": e.trace_ignore}));
            }
            wo["kinds"] = Value::Object(kinds);
        }
        o.insert("workspaces".into(), wo);
        let a = &self.automation;
        o.insert(
            "automation".into(),
            json!({"boundaries": a.boundaries, "landing": a.landing, "ready_check": a.ready_check, "green": a.green, "hold_ms": a.hold_ms, "sync": a.sync, "lander": a.lander}),
        );
        if !a.owners.is_empty() {
            let mut owners = Map::new();
            for (k, _) in &a.owners {
                let e = a.for_owner(Some(k));
                owners.insert(k.clone(), json!({"boundaries": e.boundaries, "landing": e.landing, "ready_check": e.ready_check, "green": e.green, "hold_ms": e.hold_ms, "sync": e.sync, "lander": e.lander}));
            }
            o["automation"]["owners"] = Value::Object(owners);
        }
        let b = &self.branches;
        o.insert(
            "branches".into(),
            json!({"remote": b.remote, "target": b.target, "fetch_interval_ms": b.fetch_interval_ms, "publish": b.publish, "private": b.private, "dormant_after_ms": b.dormant_after_ms, "pull_requests": b.pull_requests}),
        );
        let y = &self.sync;
        o.insert("sync".into(), json!({"transport": y.transport, "command": y.command, "remote": y.remote, "interval_ms": y.interval_ms, "idle_interval_ms": y.idle_interval_ms, "content": y.content}));
        o.insert("source".into(), json!(self.source));
        o.insert("profile".into(), json!(self.profile));
        o.insert("from_profile".into(), json!(self.from_profile));
        // `target` is added to the object when a file sets it, after the keys above.
        if let Some(t) = &self.target {
            o.insert("target".into(), json!(t));
        }
        Value::Object(o)
    }

    /// The effective action for a workspace-relative path (last matching path rule wins).
    pub fn rule_for(&self, rel_path: &str) -> EffectiveRule {
        let p = rel_path.strip_prefix("./").unwrap_or(rel_path);
        for (i, r) in self.path_rules.iter().enumerate().rev() {
            if rule_regex(&r.paths).is_match(p) {
                let ttl = r.lease_ttl.as_deref().and_then(parse_duration).unwrap_or(self.lease_ttl_ms);
                return EffectiveRule { action: r.on_conflict.unwrap_or(self.default_action), lease_ttl_ms: ttl, rule_index: Some(i) };
            }
        }
        EffectiveRule { action: self.default_action, lease_ttl_ms: self.lease_ttl_ms, rule_index: None }
    }
}

pub fn repo_policy_path(workspace_root: &Path) -> PathBuf {
    workspace_root.join(REPO_POLICY_FILE)
}

/// The local, uncommitted policy: next to the repository's state.
pub fn local_policy_path(common_dir: &Path) -> PathBuf {
    state_dir_for(common_dir).join("policy.json")
}

fn read_optional(file: &Path) -> Result<Option<String>, PolicyError> {
    match std::fs::read(file) {
        Ok(b) => Ok(Some(String::from_utf8_lossy(&b).into_owned())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound || e.raw_os_error() == Some(20) => Ok(None),
        Err(e) => Err(PolicyError(format!("{}: cannot read: {}", file.display(), io_message(&e, file)))),
    }
}

/// An I/O error in Node's words (`EISDIR: illegal operation on a directory, read`).
fn io_message(e: &std::io::Error, file: &Path) -> String {
    match e.raw_os_error() {
        Some(21) => "EISDIR: illegal operation on a directory, read".into(),
        Some(13) => format!("EACCES: permission denied, open '{}'", file.display()),
        _ => e.to_string(),
    }
}

/// Load the workspace's policy file, layered with the local one.
pub fn load_policy(workspace_root: Option<&Path>, common_dir: &Path) -> Result<Policy, PolicyError> {
    let mut policy = default_policy();
    let mut sources = vec![];
    let mut files = vec![];
    if let Some(w) = workspace_root {
        files.push(repo_policy_path(w));
    }
    files.push(local_policy_path(common_dir));
    for file in files {
        let Some(text) = read_optional(&file)? else { continue };
        let name = file.to_string_lossy().into_owned();
        apply_layer(&mut policy, parse_policy_text(&text, &name)?);
        sources.push(name);
    }
    policy.source = (!sources.is_empty()).then(|| sources.join(" + "));
    Ok(policy)
}

/// Layer a committed policy read from a target tree with the usual local policy.
pub fn load_policy_from_text(text: Option<&str>, source: &str, common_dir: &Path) -> Result<Policy, PolicyError> {
    let mut policy = default_policy();
    let mut sources = vec![];
    if let Some(t) = text {
        apply_layer(&mut policy, parse_policy_text(t, source)?);
        sources.push(source.to_string());
    }
    let local = local_policy_path(common_dir);
    if let Some(t) = read_optional(&local)? {
        let name = local.to_string_lossy().into_owned();
        apply_layer(&mut policy, parse_policy_text(&t, &name)?);
        sources.push(name);
    }
    policy.source = (!sources.is_empty()).then(|| sources.join(" + "));
    Ok(policy)
}

/// A policy given as an object (the SDK): the policy.json shape, whole or in part (`version` may be left out).
pub fn layer_policy(policy: &mut Policy, raw: &Value, source: &str) -> Result<(), PolicyError> {
    let raw = match raw {
        Value::Object(o) if !o.contains_key("version") => {
            let mut m = Map::new();
            m.insert("version".into(), json!(1));
            m.extend(o.clone());
            Value::Object(m)
        }
        v => v.clone(),
    };
    apply_layer(policy, validate_policy(&raw, source)?);
    policy.source = Some(match &policy.source {
        Some(s) => format!("{s} + {source}"),
        None => source.to_string(),
    });
    Ok(())
}

// ---- validation ----

/// One validated file; None = not set (so layering can tell "unset" from "default").
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PolicyLayer {
    pub target: Option<String>,
    pub profile: Option<&'static str>,
    pub warn_enabled: Option<bool>,
    pub warn_uncommitted: Option<bool>,
    pub warn_relevance: Option<&'static str>,
    pub warn_other_users: Option<&'static str>,
    pub warn_commands: Option<&'static str>,
    pub warn_idle_after_ms: Option<Option<i64>>,
    pub warn_dormant_after_ms: Option<Option<i64>>,
    pub warn_reads_fade_after_ms: Option<Option<i64>>,
    pub warn_max_per_delivery: Option<i64>,
    pub signals_delivery: Vec<(&'static str, &'static str)>,
    pub signals_tier: Vec<(&'static str, &'static str)>,
    pub signals_budget: Option<i64>,
    pub signals_subscriptions: Vec<Subscription>,
    pub signals_sync_digest: Option<bool>,
    pub signals_arrival: Option<bool>,
    pub signals_events: Option<&'static str>,
    pub signals_observers: Option<Vec<String>>,
    pub default_action: Option<&'static str>,
    pub lease_ttl_ms: Option<i64>,
    pub lease_unreachable: Option<&'static str>,
    /// Some(None): `"off"`.
    pub lease_abandon_attached_ms: Option<Option<i64>>,
    pub path_rules: Vec<PathRule>,
    pub isolation: Option<&'static str>,
    pub rules: Option<Vec<(&'static str, RuleOverride)>>,
    pub landing: LandingLayer,
    pub workspaces: WorkspacesLayer,
    pub automation: AutomationLayer,
    pub branches_remote: Option<String>,
    pub branches_target: Option<String>,
    pub branches_fetch_interval_ms: Option<i64>,
    pub branches_publish: Option<Vec<String>>,
    pub branches_private: Option<Vec<String>>,
    pub branches_dormant_after_ms: Option<i64>,
    pub branches_pull_requests: Option<&'static str>,
    pub sync_transport: Option<&'static str>,
    pub sync_command: Option<String>,
    pub sync_remote: Option<String>,
    pub sync_interval_ms: Option<i64>,
    pub sync_idle_interval_ms: Option<i64>,
    pub sync_content: Option<&'static str>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct LandingLayer {
    pub checks: Option<Vec<String>>,
    pub setup: Option<Vec<String>>,
    pub validate: Option<bool>,
    pub stale_reads: Option<&'static str>,
    pub ww: Option<&'static str>,
    pub reads: Option<&'static str>,
    pub scope: Option<&'static str>,
    pub strategy: Option<&'static str>,
    pub timeout_ms: Option<i64>,
    pub accumulate: Option<bool>,
    pub warn: Option<bool>,
    pub max_wait_ms: Option<i64>,
    pub starvation_after: Option<i64>,
    pub reservation_grace_ms: Option<i64>,
    pub conflict_markers: Option<bool>,
    pub conflict_markers_exempt: Option<Vec<String>>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct WorkspacesLayer {
    pub root: Option<Option<String>>,
    pub branch_prefix: Option<String>,
    pub foreign_base: Option<&'static str>,
    pub shared: Option<&'static str>,
    pub allow_reads: Option<Vec<String>>,
    pub allow_writes: Option<Vec<String>>,
    pub publish_interval_ms: Option<i64>,
    pub trace_ignore: Option<Vec<String>>,
    /// `workspaces.kinds`: the same keys, for the workspaces of one kind.
    pub kinds: Vec<(String, WorkspacesLayer)>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct AutomationLayer {
    pub boundaries: Option<&'static str>,
    pub landing: Option<&'static str>,
    pub ready_check: Option<&'static str>,
    pub green: Option<Option<Vec<String>>>,
    pub hold_ms: Option<i64>,
    pub sync: Option<&'static str>,
    pub lander: Option<&'static str>,
    /// `automation.owners`: the same keys, for the work of one owner.
    pub owners: Vec<(String, AutomationLayer)>,
}

/// `workspaces` (or, `top` false, one of its `kinds`), checked.
fn workspaces_layer(c: &V<'_>, v: &Value, at: &str, top: bool) -> Result<WorkspacesLayer, PolicyError> {
    let keys: &[&str] = if top { &["root", "branch_prefix", "foreign_base", "shared", "allow_reads", "allow_writes", "publish_interval", "trace_ignore", "kinds"] } else { &["root", "branch_prefix", "foreign_base", "shared", "allow_reads", "allow_writes", "publish_interval", "trace_ignore"] };
    let mut layer = WorkspacesLayer::default();
    {
        let w = c.obj(v, at, keys)?;
        if let Some(r) = w.get("root") {
            match r {
                Value::Null => layer.root = Some(None),
                Value::String(s) if !s.trim().is_empty() => layer.root = Some(Some(s.clone())),
                _ => return c.fail(&format!("{at}.root"), &format!("expected a directory path or null, got {}", describe(Some(r)))),
            }
        }
        if let Some(b) = w.get("branch_prefix") {
            let bad = |s: &str| s.chars().any(|ch| ch.is_whitespace() || "~^:?*[\\".contains(ch)) || s.contains("..");
            match b {
                Value::String(s) if !bad(s) => layer.branch_prefix = Some(s.clone()),
                _ => return c.fail(&format!("{at}.branch_prefix"), &format!("expected a branch name prefix like \"mascc/\", got {}", describe(Some(b)))),
            }
        }
        if let Some(x) = w.get("foreign_base") {
            layer.foreign_base = Some(c.one_of(x, &format!("{at}.foreign_base"), &["reject", "allow"])?);
        }
        if let Some(x) = w.get("shared") {
            layer.shared = Some(c.one_of(x, &format!("{at}.shared"), &["warn", "steer"])?);
        }
        for key in ["allow_reads", "allow_writes", "trace_ignore"] {
            let Some(x) = w.get(key) else { continue };
            let Value::Array(list) = x else {
                return c.fail(&format!("{at}.{key}"), &format!("expected an array of globs, got {}", describe(Some(x))));
            };
            let mut globs = vec![];
            for (j, p) in list.iter().enumerate() {
                let pw = format!("{at}.{key}[{j}]");
                let s = match p {
                    Value::String(s) if !s.is_empty() && s != "/" => s,
                    _ => return c.fail(&pw, &format!("expected a non-empty glob string, got {}", describe(Some(p)))),
                };
                if s.starts_with('!') {
                    return c.fail(&pw, &format!("negated patterns are not supported (got {})", describe(Some(p))));
                }
                if s.contains('\\') {
                    return c.fail(&pw, &format!("use forward slashes in globs (got {})", describe(Some(p))));
                }
                globs.push(s.clone());
            }
            if key == "allow_reads" {
                layer.allow_reads = Some(globs);
            } else if key == "allow_writes" {
                layer.allow_writes = Some(globs);
            } else {
                layer.trace_ignore = Some(globs);
            }
        }
        if let Some(x) = w.get("publish_interval") {
            layer.publish_interval_ms = Some(c.duration_or_zero(x, &format!("{at}.publish_interval"))?);
        }
        if let Some(kinds) = w.get("kinds") {
            let Value::Object(m) = kinds else {
                return c.fail(&format!("{at}.kinds"), &format!("expected an object of workspace kinds, got {}", describe(Some(kinds))));
            };
            for (k, kv) in m {
                if k.is_empty() || !k.chars().all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '-') {
                    return c.fail(&format!("{at}.kinds"), &format!("expected a kind name like \"git-worktree\", got {}", describe(Some(&Value::String(k.clone())))));
                }
                let kl = workspaces_layer(c, kv, &format!("{at}.kinds.{k}"), false)?;
                layer.kinds.push((k.clone(), kl));
            }
        }
    }
    Ok(layer)
}

pub fn parse_policy_text(text: &str, file: &str) -> Result<PolicyLayer, PolicyError> {
    let raw: Value = serde_json::from_str(text).map_err(|e| PolicyError(format!("{file}: invalid JSON: {}", json_error(&e, text))))?;
    validate_policy(&raw, file)
}

/// A JSON syntax error, roughly in V8's words (only the "invalid JSON" prefix is contract).
fn json_error(e: &serde_json::Error, text: &str) -> String {
    if text.trim().is_empty() {
        return "Unexpected end of JSON input".into();
    }
    format!("{e}")
}

/// `describe(v)` of the TypeScript build: what a wrong value is, in an error message.
pub fn describe(v: Option<&Value>) -> String {
    match v {
        None => "nothing".into(),
        Some(Value::Array(_)) => "an array".into(),
        Some(Value::Null) => "null".into(),
        Some(Value::Object(_)) => "an object".into(),
        Some(Value::String(s)) => quote(s),
        Some(Value::Number(n)) => js_number(n.as_f64().unwrap_or(f64::NAN)),
        Some(Value::Bool(b)) => b.to_string(),
    }
}

fn join(where_: &str, key: &str) -> String {
    if where_.is_empty() {
        key.to_string()
    } else {
        format!("{where_}.{key}")
    }
}

type Obj<'a> = &'a Map<String, Value>;

struct V<'f> {
    file: &'f str,
}

impl V<'_> {
    fn fail<T>(&self, where_: &str, msg: &str) -> Result<T, PolicyError> {
        Err(PolicyError(if where_.is_empty() { format!("{}: {msg}", self.file) } else { format!("{}: {where_}: {msg}", self.file) }))
    }

    fn obj<'a>(&self, v: &'a Value, where_: &str, keys: &[&str]) -> Result<Obj<'a>, PolicyError> {
        let Value::Object(o) = v else {
            return self.fail(where_, &format!("expected an object, got {}", describe(Some(v))));
        };
        for (k, val) in o {
            if k == "$comment" {
                let ok = matches!(val, Value::String(_)) || matches!(val, Value::Array(a) if a.iter().all(|s| s.is_string()));
                if !ok {
                    return self.fail(&join(where_, k), &format!("expected a string or an array of strings, got {}", describe(Some(val))));
                }
            } else if !keys.contains(&k.as_str()) {
                let path = join(where_, k);
                return self.fail(&path, &format!("unknown key (expected one of: {})", keys.join(", ")));
            }
        }
        Ok(o)
    }

    fn one_of(&self, v: &Value, where_: &str, allowed: &[&'static str]) -> Result<&'static str, PolicyError> {
        if let Value::String(s) = v {
            if let Some(a) = allowed.iter().find(|a| **a == s) {
                return Ok(a);
            }
        }
        self.fail(where_, &format!("expected one of {}, got {}", allowed.join(", "), describe(Some(v))))
    }

    fn duration(&self, v: &Value, where_: &str) -> Result<i64, PolicyError> {
        let Value::String(s) = v else {
            return self.fail(where_, &format!("expected a duration string like \"90s\", \"30m\", \"2h\" or \"1d\", got {}", describe(Some(v))));
        };
        match parse_duration(s) {
            Some(ms) => Ok(ms),
            None => self.fail(where_, &format!("expected a duration like \"90s\", \"30m\", \"2h\" or \"1d\", got {}", describe(Some(v)))),
        }
    }

    /// A duration (also in ms: `"250ms"`), or `"0"` / `0` for none (publish at every write).
    fn duration_or_zero(&self, v: &Value, where_: &str) -> Result<i64, PolicyError> {
        match v {
            Value::Number(n) if n.as_i64() == Some(0) => Ok(0),
            Value::String(s) if s.trim() == "0" => Ok(0),
            Value::String(s) if s.trim().strip_suffix("ms").is_some_and(|d| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit())) => {
                Ok(s.trim().trim_end_matches("ms").parse::<i64>().unwrap_or(0))
            }
            _ => self.duration(v, where_),
        }
    }

    fn boolean(&self, v: &Value, where_: &str) -> Result<bool, PolicyError> {
        match v {
            Value::Bool(b) => Ok(*b),
            _ => self.fail(where_, &format!("expected true or false, got {}", describe(Some(v)))),
        }
    }
}

fn is_integer(v: &Value) -> Option<f64> {
    let n = v.as_f64()?;
    (n.is_finite() && n.fract() == 0.0).then_some(n)
}

/// Validate a parsed policy file. Unknown keys are errors (except `$comment`).
pub fn validate_policy(raw: &Value, file: &str) -> Result<PolicyLayer, PolicyError> {
    let c = V { file };
    let top = c.obj(raw, "", &["version", "target", "profile", "isolation", "rules", "warn", "signals", "default_action", "lease", "path_rules", "landing", "workspaces", "automation", "branches", "sync"])?;
    match top.get("version") {
        None => return c.fail("version", "missing (expected 1)"),
        Some(v) if v.as_f64() == Some(1.0) => {}
        Some(v) => return c.fail("version", &format!("unsupported version {} (expected 1)", describe(Some(v)))),
    }
    let mut layer = PolicyLayer::default();

    if let Some(v) = top.get("profile") {
        layer.profile = Some(c.one_of(v, "profile", PROFILES)?);
    }
    if let Some(v) = top.get("isolation") {
        layer.isolation = Some(c.one_of(v, "isolation", ISOLATIONS)?);
    }
    if let Some(v) = top.get("rules") {
        let r = c.obj(v, "rules", RULE_IDS)?;
        let mut out: Vec<(&'static str, RuleOverride)> = vec![];
        for (id, val) in r {
            if id == "$comment" {
                continue;
            }
            let where_ = format!("rules.{id}");
            let id: &'static str = RULE_IDS.iter().find(|k| **k == id).expect("checked by obj");
            let entry = rule_entry(&c, val, &where_, id)?;
            out.push((id, entry));
        }
        layer.rules = Some(out);
    }
    if let Some(v) = top.get("target") {
        match v {
            Value::String(s) if !s.trim().is_empty() => layer.target = Some(s.clone()),
            _ => return c.fail("target", &format!("expected a branch name, got {}", describe(Some(v)))),
        }
    }
    if let Some(v) = top.get("warn") {
        let n = c.obj(v, "warn", &["enabled", "max_per_delivery", "relevance", "uncommitted", "other_users", "commands", "idle_after", "dormant_after", "reads_fade_after"])?;
        let off_or = |x: &Value, at: &str| -> Result<Option<i64>, PolicyError> {
            match x {
                Value::String(t) if t.trim() == "off" => Ok(None),
                _ => Ok(Some(c.duration_or_zero(x, at)?).filter(|ms| *ms > 0)),
            }
        };
        if let Some(x) = n.get("idle_after") {
            layer.warn_idle_after_ms = Some(off_or(x, "warn.idle_after")?);
        }
        if let Some(x) = n.get("dormant_after") {
            layer.warn_dormant_after_ms = Some(off_or(x, "warn.dormant_after")?);
        }
        if let Some(x) = n.get("reads_fade_after") {
            layer.warn_reads_fade_after_ms = Some(off_or(x, "warn.reads_fade_after")?);
        }
        if let Some(x) = n.get("commands") {
            layer.warn_commands = Some(c.one_of(x, "warn.commands", &["auto", "on", "off"])?);
        }
        if let Some(x) = n.get("other_users") {
            layer.warn_other_users = Some(c.one_of(x, "warn.other_users", &["all", "names", "none"])?);
        }
        if let Some(x) = n.get("enabled") {
            layer.warn_enabled = Some(c.boolean(x, "warn.enabled")?);
        }
        if let Some(x) = n.get("uncommitted") {
            layer.warn_uncommitted = Some(c.boolean(x, "warn.uncommitted")?);
        }
        if let Some(x) = n.get("relevance") {
            layer.warn_relevance = Some(c.one_of(x, "warn.relevance", RELEVANCES)?);
        }
        if let Some(m) = n.get("max_per_delivery") {
            match is_integer(m) {
                Some(i) if (1.0..=MAX_PER_DELIVERY_LIMIT as f64).contains(&i) => layer.warn_max_per_delivery = Some(i as i64),
                _ => {
                    return c.fail("warn.max_per_delivery", &format!("expected an integer from 1 to {MAX_PER_DELIVERY_LIMIT}, got {}", describe(Some(m))));
                }
            }
        }
    }
    if let Some(v) = top.get("signals") {
        signals_layer(&c, v, &mut layer)?;
    }
    if let Some(v) = top.get("default_action") {
        layer.default_action = Some(c.one_of(v, "default_action", CONFLICT_ACTIONS)?);
    }
    if let Some(v) = top.get("sync") {
        let y = c.obj(v, "sync", &["transport", "command", "remote", "interval", "idle_interval", "content"])?;
        if let Some(x) = y.get("content") {
            layer.sync_content = Some(c.one_of(x, "sync.content", SYNC_CONTENTS)?);
        }
        if let Some(x) = y.get("transport") {
            layer.sync_transport = Some(c.one_of(x, "sync.transport", SYNC_TRANSPORTS)?);
        }
        if let Some(x) = y.get("command") {
            match x {
                Value::String(s) if !s.trim().is_empty() => layer.sync_command = Some(s.clone()),
                _ => return c.fail("sync.command", &format!("expected a command line, got {}", describe(Some(x)))),
            }
        }
        if let Some(x) = y.get("remote") {
            match x {
                Value::String(s) if !s.trim().is_empty() && !s.chars().any(char::is_whitespace) => layer.sync_remote = Some(s.clone()),
                _ => return c.fail("sync.remote", &format!("expected a remote's name or URL, got {}", describe(Some(x)))),
            }
        }
        for (key, slot) in [("interval", &mut layer.sync_interval_ms), ("idle_interval", &mut layer.sync_idle_interval_ms)] {
            if let Some(x) = y.get(key) {
                let ms = c.duration_or_zero(x, &format!("sync.{key}"))?;
                if ms <= 0 {
                    return c.fail(&format!("sync.{key}"), &format!("expected a duration like \"2s\" or \"500ms\", got {}", describe(Some(x))));
                }
                *slot = Some(ms);
            }
        }
    }
    if let Some(v) = top.get("branches") {
        let b = c.obj(v, "branches", &["remote", "target", "fetch_interval", "publish", "private", "dormant_after", "pull_requests"])?;
        for (key, slot) in [("remote", &mut layer.branches_remote), ("target", &mut layer.branches_target)] {
            if let Some(x) = b.get(key) {
                match x {
                    Value::String(s) if !s.trim().is_empty() && !s.chars().any(char::is_whitespace) => *slot = Some(s.clone()),
                    _ => return c.fail(&format!("branches.{key}"), &format!("expected a name, got {}", describe(Some(x)))),
                }
            }
        }
        if let Some(x) = b.get("fetch_interval") {
            layer.branches_fetch_interval_ms = Some(match x {
                Value::String(s) if s.trim() == "off" => 0,
                _ => c.duration_or_zero(x, "branches.fetch_interval")?,
            });
        }
        for (key, slot) in [("publish", &mut layer.branches_publish), ("private", &mut layer.branches_private)] {
            let Some(x) = b.get(key) else { continue };
            let Value::Array(list) = x else {
                return c.fail(&format!("branches.{key}"), &format!("expected an array of branch-name globs, got {}", describe(Some(x))));
            };
            let mut globs = vec![];
            for (j, p) in list.iter().enumerate() {
                match p {
                    Value::String(s) if !s.trim().is_empty() && !s.chars().any(|ch| ch.is_whitespace() || ch == '\\') && !s.starts_with('!') => globs.push(s.clone()),
                    _ => return c.fail(&format!("branches.{key}[{j}]"), &format!("expected a branch-name glob like \"spike/*\" (no spaces, no backslash, no leading !), got {}", describe(Some(p)))),
                }
            }
            *slot = Some(globs);
        }
        if let Some(x) = b.get("dormant_after") {
            layer.branches_dormant_after_ms = Some(match x {
                Value::String(s) if s.trim() == "off" => 0,
                _ => c.duration_or_zero(x, "branches.dormant_after")?,
            });
        }
        if let Some(x) = b.get("pull_requests") {
            layer.branches_pull_requests = Some(c.one_of(x, "branches.pull_requests", PULL_REQUEST_SOURCES)?);
        }
    }
    if let Some(v) = top.get("lease") {
        let l = c.obj(v, "lease", &["ttl", "unreachable", "abandon_attached_after"])?;
        if let Some(a) = l.get("abandon_attached_after") {
            layer.lease_abandon_attached_ms = Some(match a {
                Value::String(t) if t.trim() == "off" => None,
                _ => Some(c.duration_or_zero(a, "lease.abandon_attached_after")?).filter(|ms| *ms > 0),
            });
        }
        if let Some(t) = l.get("ttl") {
            layer.lease_ttl_ms = Some(c.duration(t, "lease.ttl")?);
        }
        if let Some(u) = l.get("unreachable") {
            layer.lease_unreachable = Some(c.one_of(u, "lease.unreachable", &["allow", "ask", "deny"])?);
        }
    }
    if let Some(v) = top.get("path_rules") {
        let Value::Array(list) = v else {
            return c.fail("path_rules", &format!("expected an array, got {}", describe(Some(v))));
        };
        for (i, r) in list.iter().enumerate() {
            let where_ = format!("path_rules[{i}]");
            let o = c.obj(r, &where_, &["paths", "on_conflict", "lease_ttl"])?;
            let paths_v = match o.get("paths") {
                None => return c.fail(&format!("{where_}.paths"), "missing (expected an array of globs)"),
                Some(p) => p,
            };
            let paths_list = match paths_v {
                Value::Array(a) if !a.is_empty() => a,
                _ => return c.fail(&format!("{where_}.paths"), &format!("expected a non-empty array of globs, got {}", describe(Some(paths_v)))),
            };
            let mut paths = vec![];
            for (j, p) in paths_list.iter().enumerate() {
                let pw = format!("{where_}.paths[{j}]");
                let s = match p {
                    Value::String(s) if !s.is_empty() && s != "/" => s,
                    _ => return c.fail(&pw, &format!("expected a non-empty glob string, got {}", describe(Some(p)))),
                };
                if s.starts_with('!') {
                    return c.fail(&pw, &format!("negated patterns are not supported (got {}); add a later rule instead", describe(Some(p))));
                }
                if s.contains('\\') {
                    return c.fail(&pw, &format!("use forward slashes in globs (got {})", describe(Some(p))));
                }
                paths.push(s.clone());
            }
            let mut rule = PathRule { paths, on_conflict: None, lease_ttl: None };
            if let Some(a) = o.get("on_conflict") {
                rule.on_conflict = Some(c.one_of(a, &format!("{where_}.on_conflict"), CONFLICT_ACTIONS)?);
            }
            if let Some(t) = o.get("lease_ttl") {
                c.duration(t, &format!("{where_}.lease_ttl"))?;
                rule.lease_ttl = t.as_str().map(String::from);
            }
            layer.path_rules.push(rule);
        }
    }
    if let Some(v) = top.get("landing") {
        let g = c.obj(v, "landing", &["checks", "setup", "validate", "stale_reads", "ww", "reads", "scope", "strategy", "timeout", "accumulate", "warn", "contention", "conflict_markers"])?;
        let commands = |v: &Value, where_: &str| -> Result<Vec<String>, PolicyError> {
            match v {
                Value::Array(a) if a.iter().all(|x| x.as_str().is_some_and(|s| !s.trim().is_empty())) => {
                    Ok(a.iter().filter_map(|x| x.as_str().map(String::from)).collect())
                }
                _ => c.fail(where_, &format!("expected an array of shell commands, got {}", describe(Some(v)))),
            }
        };
        let l = &mut layer.landing;
        if let Some(x) = g.get("checks") {
            l.checks = Some(commands(x, "landing.checks")?);
        }
        if let Some(x) = g.get("setup") {
            l.setup = Some(commands(x, "landing.setup")?);
        }
        if let Some(x) = g.get("stale_reads") {
            l.stale_reads = Some(c.one_of(x, "landing.stale_reads", &["symbol", "symbol-strict", "lines"])?);
        }
        if let Some(x) = g.get("reads") {
            l.reads = Some(c.one_of(x, "landing.reads", &["snapshot", "read-committed", "read-set"])?);
        }
        if let Some(x) = g.get("scope") {
            l.scope = Some(c.one_of(x, "landing.scope", &["whole", "selective", "maximal"])?);
        }
        if let Some(x) = g.get("ww") {
            l.ww = Some(c.one_of(x, "landing.ww", &["symbol", "lines"])?);
        }
        if let Some(x) = g.get("strategy") {
            l.strategy = Some(c.one_of(x, "landing.strategy", &["merge", "rebase"])?);
        }
        if let Some(x) = g.get("timeout") {
            l.timeout_ms = Some(c.duration(x, "landing.timeout")?);
        }
        if let Some(x) = g.get("validate") {
            l.validate = Some(c.boolean(x, "landing.validate")?);
        }
        if let Some(x) = g.get("accumulate") {
            l.accumulate = Some(c.boolean(x, "landing.accumulate")?);
        }
        if let Some(x) = g.get("warn") {
            l.warn = Some(c.boolean(x, "landing.warn")?);
        }
        if let Some(x) = g.get("conflict_markers") {
            match x {
                Value::Bool(b) => l.conflict_markers = Some(*b),
                Value::Object(_) => {
                    let m = c.obj(x, "landing.conflict_markers", &["check", "exempt"])?;
                    if let Some(y) = m.get("check") {
                        l.conflict_markers = Some(c.boolean(y, "landing.conflict_markers.check")?);
                    }
                    if let Some(y) = m.get("exempt") {
                        match y {
                            Value::Array(a) if a.iter().all(|g| g.as_str().is_some_and(|s| !s.trim().is_empty())) => {
                                l.conflict_markers_exempt = Some(a.iter().filter_map(|g| g.as_str().map(String::from)).collect());
                            }
                            _ => return c.fail("landing.conflict_markers.exempt", &format!("expected an array of path globs, got {}", describe(Some(y)))),
                        }
                    }
                }
                _ => return c.fail("landing.conflict_markers", &format!("expected true, false or {{ \"check\", \"exempt\" }}, got {}", describe(Some(x)))),
            }
        }
        if let Some(x) = g.get("contention") {
            let ct = c.obj(x, "landing.contention", &["max_wait", "starvation_after", "reservation_grace"])?;
            if let Some(y) = ct.get("max_wait") {
                l.max_wait_ms = Some(c.duration(y, "landing.contention.max_wait")?);
            }
            if let Some(y) = ct.get("reservation_grace") {
                l.reservation_grace_ms = Some(c.duration(y, "landing.contention.reservation_grace")?);
            }
            if let Some(n) = ct.get("starvation_after") {
                match is_integer(n) {
                    Some(i) if i >= 0.0 => l.starvation_after = Some(i as i64),
                    _ => {
                        return c.fail(
                            "landing.contention.starvation_after",
                            &format!("expected a whole number ≥ 0 (0 turns it off), got {}", describe(Some(n))),
                        )
                    }
                }
            }
        }
    }
    if let Some(v) = top.get("workspaces") {
        layer.workspaces = workspaces_layer(&c, v, "workspaces", true)?;
    }
    if let Some(v) = top.get("automation") {
        layer.automation = automation_layer(&c, v, "automation", true)?;
    }
    Ok(layer)
}

/// `automation` (or, `top` false, one of its `owners`), checked.
fn automation_layer(c: &V<'_>, v: &Value, at: &str, top: bool) -> Result<AutomationLayer, PolicyError> {
    let mut layer = AutomationLayer::default();
    {
        let keys: &[&str] = if top { &["boundaries", "landing", "ready_check", "green", "hold", "sync", "lander", "owners"] } else { &["boundaries", "landing", "ready_check", "green", "hold", "sync", "lander"] };
        let a = c.obj(v, at, keys)?;
        let al = &mut layer;
        if let Some(x) = a.get("boundaries") {
            al.boundaries = Some(c.one_of(x, &format!("{at}.boundaries"), &["manual", "assisted", "autonomous"])?);
        }
        if let Some(x) = a.get("landing") {
            al.landing = Some(c.one_of(x, &format!("{at}.landing"), &["manual", "auto", "on-done", "on-turn"])?);
        }
        if let Some(x) = a.get("sync") {
            al.sync = Some(c.one_of(x, &format!("{at}.sync"), &["off", "advise", "auto"])?);
        }
        if let Some(x) = a.get("lander") {
            al.lander = Some(c.one_of(x, &format!("{at}.lander"), &["agent", "harness"])?);
        }
        if let Some(x) = a.get("ready_check") {
            al.ready_check = Some(c.one_of(x, &format!("{at}.ready_check"), &["validate", "full"])?);
        }
        if let Some(g) = a.get("green") {
            let list = match g {
                Value::Null => None,
                Value::Array(arr) if arr.iter().all(|x| x.as_str().is_some_and(|s| !s.trim().is_empty())) => {
                    Some(arr.iter().filter_map(|x| x.as_str().map(String::from)).collect::<Vec<_>>())
                }
                _ => {
                    return c.fail(&format!("{at}.green"), &format!("expected an array of regular expressions (strings) or null, got {}", describe(Some(g))));
                }
            };
            for (i, re) in list.iter().flatten().enumerate() {
                if let Err(e) = js_regex_check(re) {
                    return c.fail(&format!("{at}.green[{i}]"), &format!("invalid regular expression: Invalid regular expression: /{re}/: {e}"));
                }
            }
            al.green = Some(list);
        }
        if let Some(h) = a.get("hold") {
            let zero = h.as_str().is_some_and(|s| {
                let t = s.trim();
                let digits = t.trim_end_matches(['s', 'm', 'h', 'd']);
                t.len() - digits.len() <= 1 && !digits.is_empty() && digits.bytes().all(|b| b == b'0')
            });
            al.hold_ms = Some(if zero { 0 } else { c.duration(h, &format!("{at}.hold"))? });
        }
        if let Some(o) = a.get("owners") {
            let Value::Object(m) = o else {
                return c.fail(&format!("{at}.owners"), &format!("expected an object of owners (as the harness names them), got {}", describe(Some(o))));
            };
            for (k, kv) in m {
                if k.trim().is_empty() {
                    return c.fail(&format!("{at}.owners"), "expected an owner's name, got an empty key");
                }
                let ol = automation_layer(c, kv, &format!("{at}.owners.{k}"), false)?;
                al.owners.push((k.trim().to_string(), ol));
            }
        }
    }
    Ok(layer)
}

/// A rule's entry: "error" | "warn" | "off", or [level, { options }].
fn rule_entry(c: &V, v: &Value, where_: &str, id: &'static str) -> Result<RuleOverride, PolicyError> {
    if v.is_string() {
        return Ok(RuleOverride { level: c.one_of(v, where_, RULE_LEVELS)?, options: None });
    }
    let arr = match v {
        Value::Array(a) if (1..=2).contains(&a.len()) => a,
        _ => return c.fail(where_, &format!("expected \"error\", \"warn\", \"off\", or [level, {{ options }}], got {}", describe(Some(v)))),
    };
    let level = c.one_of(&arr[0], &format!("{where_}[0]"), RULE_LEVELS)?;
    if arr.len() == 1 {
        return Ok(RuleOverride { level, options: None });
    }
    let ow = format!("{where_}[1]");
    let o = c.obj(&arr[1], &ow, RuleOptions::allowed(id))?;
    let mut options = RuleOptions::default();
    if let Some(x) = o.get("min_severity") {
        let s = c.one_of(x, &format!("{ow}.min_severity"), SEVERITIES)?;
        options.min_severity = Severity::parse(s);
    }
    if let Some(x) = o.get("contention") {
        options.contention = Some(c.one_of(x, &format!("{ow}.contention"), &["stall", "reject"])?);
    }
    if let Some(x) = o.get("direction") {
        options.direction = Some(c.one_of(x, &format!("{ow}.direction"), &["both", "incoming", "outgoing"])?);
    }
    Ok(RuleOverride { level, options: Some(options) })
}

/// Would `new RegExp(re)` accept this? The regex crate is the judge, except for what JavaScript has and it lacks
/// (look-around, back-references), which are accepted. The error words follow V8's for the usual mistakes.
pub fn js_regex_check(re: &str) -> Result<(), String> {
    match regex::Regex::new(re) {
        Ok(_) => Ok(()),
        Err(e) => {
            let msg = e.to_string();
            if msg.contains("look-around") || msg.contains("backreferences") {
                return Ok(());
            }
            let mut depth = 0i32;
            let mut in_class = false;
            let mut esc = false;
            for ch in re.chars() {
                if esc {
                    esc = false;
                    continue;
                }
                match ch {
                    '\\' => esc = true,
                    '[' if !in_class => in_class = true,
                    ']' if in_class => in_class = false,
                    '(' if !in_class => depth += 1,
                    ')' if !in_class => {
                        depth -= 1;
                        if depth < 0 {
                            return Err("Unmatched ')'".into());
                        }
                    }
                    _ => {}
                }
            }
            if esc {
                return Err("\\ at end of pattern".into());
            }
            if in_class {
                return Err("Unterminated character class".into());
            }
            if depth > 0 {
                return Err("Unterminated group".into());
            }
            if msg.contains("repetition operator missing expression") {
                return Err("Nothing to repeat".into());
            }
            Err(msg.lines().last().unwrap_or("invalid").trim().trim_start_matches("error: ").to_string())
        }
    }
}

/// `signals`, checked.
fn signals_layer(c: &V<'_>, v: &Value, layer: &mut PolicyLayer) -> Result<(), PolicyError> {
    let o = c.obj(v, "signals", &["delivery", "tier", "budget", "subscriptions", "sync_digest", "arrival", "events", "observers"])?;
    if let Some(x) = o.get("sync_digest") {
        layer.signals_sync_digest = Some(c.boolean(x, "signals.sync_digest")?);
    }
    if let Some(x) = o.get("arrival") {
        layer.signals_arrival = Some(c.boolean(x, "signals.arrival")?);
    }
    if let Some(x) = o.get("events") {
        layer.signals_events = Some(c.one_of(x, "signals.events", EVENTS_SIGHT)?);
    }
    if let Some(x) = o.get("observers") {
        let Value::Array(items) = x else {
            return c.fail("signals.observers", &format!("expected an array of user names, got {}", describe(Some(x))));
        };
        let mut out = vec![];
        for (j, it) in items.iter().enumerate() {
            match it {
                Value::String(t) if !t.trim().is_empty() => out.push(t.trim().to_string()),
                _ => return c.fail(&format!("signals.observers[{j}]"), &format!("expected a user name, got {}", describe(Some(it)))),
            }
        }
        layer.signals_observers = Some(out);
    }
    if let Some(d) = o.get("delivery") {
        let m = c.obj(d, "signals.delivery", SIGNAL_KINDS)?;
        for (k, lv) in m {
            if k == "$comment" {
                continue;
            }
            let kind: &'static str = SIGNAL_KINDS.iter().find(|x| **x == k).expect("checked by obj");
            layer.signals_delivery.push((kind, c.one_of(lv, &format!("signals.delivery.{k}"), DELIVERY_LEVELS)?));
        }
    }
    if let Some(d) = o.get("tier") {
        let names = tier_class_names();
        let m = c.obj(d, "signals.tier", &names)?;
        for (k, lv) in m {
            if k == "$comment" {
                continue;
            }
            let class: &'static str = names.iter().find(|x| **x == k).expect("checked by obj");
            layer.signals_tier.push((class, c.one_of(lv, &format!("signals.tier.{k}"), DELIVERY_LEVELS)?));
        }
    }
    if let Some(b) = o.get("budget") {
        match is_integer(b) {
            Some(i) if i >= 0.0 => layer.signals_budget = Some(i as i64),
            _ => return c.fail("signals.budget", &format!("expected a whole number of interruptions per session per hour (0: no ceiling), got {}", describe(Some(b)))),
        }
    }
    if let Some(s) = o.get("subscriptions") {
        let Value::Array(list) = s else {
            return c.fail("signals.subscriptions", &format!("expected an array, got {}", describe(Some(s))));
        };
        for (i, e) in list.iter().enumerate() {
            let at = format!("signals.subscriptions[{i}]");
            let m = c.obj(e, &at, &["task", "agent", "paths", "names", "kinds"])?;
            let mut sub = Subscription::default();
            for key in ["task", "agent"] {
                if let Some(x) = m.get(key) {
                    match x {
                        Value::String(t) if !t.trim().is_empty() => {
                            if key == "task" {
                                sub.task = Some(t.clone());
                            } else {
                                sub.agent = Some(t.clone());
                            }
                        }
                        _ => return c.fail(&format!("{at}.{key}"), &format!("expected a name (`*` matches any run of characters), got {}", describe(Some(x)))),
                    }
                }
            }
            for key in ["paths", "names", "kinds"] {
                let Some(x) = m.get(key) else { continue };
                let Value::Array(items) = x else {
                    return c.fail(&format!("{at}.{key}"), &format!("expected an array of strings, got {}", describe(Some(x))));
                };
                let mut out = vec![];
                for (j, it) in items.iter().enumerate() {
                    let w = format!("{at}.{key}[{j}]");
                    let Value::String(t) = it else {
                        return c.fail(&w, &format!("expected a non-empty string, got {}", describe(Some(it))));
                    };
                    if t.is_empty() {
                        return c.fail(&w, &format!("expected a non-empty string, got {}", describe(Some(it))));
                    }
                    if key == "kinds" {
                        c.one_of(it, &w, SIGNAL_KINDS)?;
                    }
                    if key == "paths" && (t == "/" || t.starts_with('!') || t.contains('\\')) {
                        return c.fail(&w, &format!("expected a glob like those of path_rules, got {}", describe(Some(it))));
                    }
                    out.push(t.clone());
                }
                match key {
                    "paths" => sub.paths = out,
                    "names" => sub.names = out,
                    _ => sub.kinds = out,
                }
            }
            if sub.paths.is_empty() && sub.names.is_empty() && sub.kinds.is_empty() {
                return c.fail(&at, "expected at least one of paths, names or kinds");
            }
            layer.signals_subscriptions.push(sub);
        }
    }
    Ok(())
}

/// The profiles: `awareness` (today's defaults: many agents, one goal) and `isolation` (isolated
/// collaboration: live warnings silent but the sync digest and the landing result; the harness lands; conflict
/// markers rejected; `automation.landing` is the project's).
pub const PROFILES: &[&str] = &["awareness", "isolation"];

/// The keys a profile presets (`signals.delivery`: per kind).
pub const PROFILE_KEYS: &[&str] = &["warn.enabled", "signals.delivery", "signals.sync_digest", "signals.arrival", "signals.events", "automation.lander", "landing.conflict_markers"];

/// The kinds the `isolation` profile leaves at `interrupt`: the sync digest and the landing result.
pub const ISOLATION_HEARD: &[&str] = &["refresh", "landing"];

/// Give the keys a profile presets their value: a layer's own wins; else the profile's; else the default (a later
/// layer may change the profile, so the earlier one's preset is undone first). `from_profile` names the keys that have
/// the profile's value.
fn settle_profile(p: &mut Policy) {
    let d = default_policy();
    let explicit = |k: &str| p.explicit.contains(&k);
    let (we, sd, la, cm) = (explicit("warn.enabled"), explicit("signals.sync_digest"), explicit("automation.lander"), explicit("landing.conflict_markers"));
    let ev = explicit("signals.events");
    if !ev {
        p.signals.events = d.signals.events;
    }
    let ar = explicit("signals.arrival");
    if !ar {
        p.signals.arrival = d.signals.arrival;
    }
    if !we {
        p.warn.enabled = d.warn.enabled;
    }
    if !sd {
        p.signals.sync_digest = d.signals.sync_digest;
    }
    if !la {
        p.automation.lander = d.automation.lander;
    }
    if !cm {
        p.landing.conflict_markers = d.landing.conflict_markers;
    }
    p.signals.profile_delivery.clear();
    p.from_profile.clear();
    if p.profile != "isolation" {
        return;
    }
    let mut from: Vec<String> = vec![];
    for k in SIGNAL_KINDS.iter().filter(|k| !ISOLATION_HEARD.contains(k)) {
        p.signals.profile_delivery.push((k, "silent"));
        if !p.signals.delivery.iter().any(|(x, _)| x == k) {
            from.push(format!("signals.delivery.{k}"));
        }
    }
    if !we {
        p.warn.enabled = true; // the digest and the landing result are delivered; live warnings are silent by delivery
        from.push("warn.enabled".into());
    }
    if !sd {
        p.signals.sync_digest = true;
        from.push("signals.sync_digest".into());
    }
    if !ev {
        p.signals.events = "owners"; // what open work reads and writes is its owner's (spec/grpc.md "Events")
        from.push("signals.events".into());
    }
    if !ar {
        p.signals.arrival = false; // no live news of others' open work: they meet at the sync and the landing
        from.push("signals.arrival".into());
    }
    if !la {
        p.automation.lander = "harness";
        from.push("automation.lander".into());
    }
    if !cm {
        p.landing.conflict_markers = true;
        from.push("landing.conflict_markers".into());
    }
    p.from_profile = from;
}

fn apply_layer(policy: &mut Policy, layer: PolicyLayer) {
    // The keys a profile presets, when this layer sets them itself: they win over any profile, in any layer.
    let mut mark = |key: &'static str, set: bool| {
        if set && !policy.explicit.contains(&key) {
            policy.explicit.push(key);
        }
    };
    mark("warn.enabled", layer.warn_enabled.is_some());
    mark("signals.sync_digest", layer.signals_sync_digest.is_some());
    mark("signals.events", layer.signals_events.is_some());
    mark("signals.arrival", layer.signals_arrival.is_some());
    mark("automation.lander", layer.automation.lander.is_some());
    mark("landing.conflict_markers", layer.landing.conflict_markers.is_some());
    if let Some(p) = layer.profile {
        policy.profile = p;
    }
    policy.signals.delivery.extend(layer.signals_delivery);
    policy.signals.tier.extend(layer.signals_tier);
    if let Some(b) = layer.signals_sync_digest {
        policy.signals.sync_digest = b;
    }
    if let Some(b) = layer.signals_arrival {
        policy.signals.arrival = b;
    }
    if let Some(e) = layer.signals_events {
        policy.signals.events = e;
    }
    if let Some(o) = layer.signals_observers {
        policy.signals.observers = o;
    }
    if let Some(b) = layer.signals_budget {
        policy.signals.budget = b;
    }
    policy.signals.subscriptions.extend(layer.signals_subscriptions);
    if let Some(t) = layer.target {
        policy.target = Some(t);
    }
    if let Some(v) = layer.warn_enabled {
        policy.warn.enabled = v;
    }
    if let Some(v) = layer.warn_max_per_delivery {
        policy.warn.max_per_delivery = v;
    }
    if let Some(v) = layer.warn_relevance {
        policy.warn.relevance = v;
    }
    if let Some(v) = layer.warn_uncommitted {
        policy.warn.uncommitted = v;
    }
    if let Some(v) = layer.warn_other_users {
        policy.warn.other_users = v;
    }
    if let Some(v) = layer.warn_commands {
        policy.warn.commands = v;
    }
    if let Some(v) = layer.default_action {
        policy.default_action = v;
    }
    if let Some(v) = layer.lease_ttl_ms {
        policy.lease_ttl_ms = v;
    }
    if let Some(v) = layer.warn_idle_after_ms {
        policy.warn.idle_after_ms = v;
    }
    if let Some(v) = layer.warn_dormant_after_ms {
        policy.warn.dormant_after_ms = v;
    }
    if let Some(v) = layer.warn_reads_fade_after_ms {
        policy.warn.reads_fade_after_ms = v;
    }
    if let Some(v) = layer.lease_abandon_attached_ms {
        policy.lease_abandon_attached_ms = v;
    }
    if let Some(v) = layer.branches_remote {
        policy.branches.remote = v;
    }
    if let Some(v) = layer.branches_target {
        policy.branches.target = Some(v);
    }
    if let Some(v) = layer.branches_fetch_interval_ms {
        policy.branches.fetch_interval_ms = v;
    }
    if let Some(v) = layer.branches_publish {
        policy.branches.publish = v;
    }
    if let Some(v) = layer.branches_private {
        policy.branches.private = v;
    }
    if let Some(v) = layer.branches_dormant_after_ms {
        policy.branches.dormant_after_ms = v;
    }
    if let Some(v) = layer.branches_pull_requests {
        policy.branches.pull_requests = v;
    }
    if let Some(v) = layer.sync_transport {
        policy.sync.transport = v;
    }
    if let Some(v) = layer.sync_command {
        policy.sync.command = Some(v);
    }
    if let Some(v) = layer.sync_remote {
        policy.sync.remote = v;
    }
    if let Some(v) = layer.sync_interval_ms {
        policy.sync.interval_ms = v;
    }
    if let Some(v) = layer.sync_idle_interval_ms {
        policy.sync.idle_interval_ms = v;
    }
    // Only ever tightened: a later layer's `full` does not undo an earlier `metadata`.
    if let Some(v) = layer.sync_content {
        policy.sync.content = stricter_content(policy.sync.content, v);
    }
    if let Some(v) = layer.lease_unreachable {
        policy.lease_unreachable = v;
    }
    policy.path_rules.extend(layer.path_rules);
    if let Some(v) = layer.isolation {
        policy.isolation = v;
    }
    if let Some(rules) = layer.rules {
        for (id, o) in rules {
            match policy.rule_overrides.iter_mut().find(|(k, _)| *k == id) {
                Some(slot) => slot.1 = o,
                None => policy.rule_overrides.push((id, o)),
            }
        }
    }
    let l = layer.landing;
    let g = &mut policy.landing;
    if let Some(v) = l.checks {
        g.checks = v;
    }
    if let Some(v) = l.setup {
        g.setup = v;
    }
    if let Some(v) = l.validate {
        g.validate = v;
    }
    if let Some(v) = l.stale_reads {
        g.stale_reads = v;
    }
    if let Some(v) = l.ww {
        g.ww = v;
    }
    if let Some(v) = l.reads {
        g.reads = v;
        g.reads_source = "policy";
    }
    if let Some(v) = l.scope {
        g.scope = v;
    }
    if let Some(v) = l.strategy {
        g.strategy = v;
    }
    if let Some(v) = l.timeout_ms {
        g.timeout_ms = v;
    }
    if let Some(v) = l.accumulate {
        g.accumulate = v;
    }
    if let Some(v) = l.warn {
        g.warn = v;
    }
    if let Some(v) = l.max_wait_ms {
        g.contention.max_wait_ms = v;
    }
    if let Some(v) = l.starvation_after {
        g.contention.starvation_after = v;
    }
    if let Some(v) = l.reservation_grace_ms {
        g.contention.reservation_grace_ms = v;
    }
    if let Some(v) = l.conflict_markers {
        g.conflict_markers = v;
    }
    if let Some(v) = l.conflict_markers_exempt {
        g.conflict_markers_exempt = v;
    }
    let w = layer.workspaces;
    if let Some(v) = w.root {
        policy.workspaces.root = v;
    }
    if let Some(v) = w.branch_prefix {
        policy.workspaces.branch_prefix = v;
    }
    if let Some(v) = w.foreign_base {
        policy.workspaces.foreign_base = v;
    }
    if let Some(v) = w.shared {
        policy.workspaces.shared = v;
    }
    if let Some(v) = w.allow_reads {
        policy.workspaces.allow_reads = v;
    }
    if let Some(v) = w.allow_writes {
        policy.workspaces.allow_writes = v;
    }
    if let Some(v) = w.publish_interval_ms {
        policy.workspaces.publish_interval_ms = v;
    }
    if let Some(v) = w.trace_ignore {
        policy.workspaces.trace_ignore = v;
    }
    for (k, l) in w.kinds {
        match policy.workspaces.kinds.iter_mut().find(|(n, _)| *n == k) {
            Some((_, existing)) => merge_workspaces_layer(existing, l),
            None => policy.workspaces.kinds.push((k, l)),
        }
    }
    let a = layer.automation;
    policy.automation.apply(&a);
    for (k, l) in a.owners {
        match policy.automation.owners.iter_mut().find(|(n, _)| *n == k) {
            Some((_, existing)) => merge_automation_layer(existing, l),
            None => policy.automation.owners.push((k, l)),
        }
    }
    settle_profile(policy);
    // The preset decides what the landing checks, unless the policy set landing.reads itself.
    policy.rules = resolve_rules(policy.isolation, &policy.rule_overrides);
    if policy.landing.reads_source == "preset" {
        policy.landing.reads = preset(policy.isolation).reads;
    }
}

// ---- durations ----

const DURATION_UNITS: &[(&str, f64)] = &[("d", 86_400_000.0), ("h", 3_600_000.0), ("m", 60_000.0), ("s", 1000.0)];

/// `90s`, `30m`, `2h`, `1d` → ms; None if malformed, zero or not a safe integer.
pub fn parse_duration(s: &str) -> Option<i64> {
    let t = s.trim();
    let unit = t.chars().last()?;
    let digits = &t[..t.len() - unit.len_utf8()];
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let mult = DURATION_UNITS.iter().find(|(u, _)| u.starts_with(unit))?.1;
    let ms = digits.parse::<f64>().ok()? * mult;
    (ms > 0.0 && ms <= 9_007_199_254_740_991.0).then_some(ms as i64)
}

/// ms → the largest whole unit: 5400000 → "90m"; sub-second values as "Nms".
pub fn format_duration(ms: i64) -> String {
    for (unit, n) in DURATION_UNITS {
        let n = *n as i64;
        if ms >= n && ms % n == 0 {
            return format!("{}{unit}", ms / n);
        }
    }
    format!("{ms}ms")
}

// ---- globs ----

/// Glob source (no anchors) for one pattern, gitignore-flavoured: `*` within a segment, `?` one non-slash character,
/// `**` as a whole segment any number of segments; a trailing `/` means everything under it; a leading `/` is ignored;
/// a pattern with no slash matches the basename at any depth.
pub fn glob_source(pattern: &str) -> String {
    let mut p = pattern.to_string();
    if p.ends_with('/') {
        p.push_str("**");
    }
    let any_depth = !p.contains('/');
    if let Some(rest) = p.strip_prefix('/') {
        p = rest.to_string();
    }
    let segs: Vec<&str> = p.split('/').collect();
    let mut out = String::from(if any_depth { "(?:.*/)?" } else { "" });
    for (i, seg) in segs.iter().enumerate() {
        let last = i == segs.len() - 1;
        if *seg == "**" {
            out.push_str(if last { ".*" } else { "(?:[^/]+/)*" });
            continue;
        }
        let mut prev = '\0';
        for ch in seg.chars() {
            match ch {
                '*' => {
                    if prev != '*' {
                        out.push_str("[^/]*");
                    }
                }
                '?' => out.push_str("[^/]"),
                c if ".+^${}()|[]\\".contains(c) => {
                    out.push('\\');
                    out.push(c);
                }
                c => out.push(c),
            }
            prev = ch;
        }
        if !last {
            out.push('/');
        }
    }
    out
}

thread_local! {
    static COMPILED: std::cell::RefCell<std::collections::HashMap<Vec<String>, Regex>> = Default::default();
}

/// The anchored alternation of a path rule's globs, compiled once per process.
fn rule_regex(paths: &[String]) -> Regex {
    COMPILED.with(|c| {
        c.borrow_mut()
            .entry(paths.to_vec())
            .or_insert_with(|| {
                let src = paths.iter().map(|g| glob_source(g)).collect::<Vec<_>>().join("|");
                Regex::new(&format!("^(?:{src})$")).expect("glob sources are valid regular expressions")
            })
            .clone()
    })
}

/// Anchored regular expression for one glob.
pub fn glob_to_regex(pattern: &str) -> Regex {
    Regex::new(&format!("^{}$", glob_source(pattern))).expect("glob sources are valid regular expressions")
}

#[cfg(test)]
mod tests;

/// `over` on top of `under`: the keys `over` sets win.
fn merge_automation_layer(under: &mut AutomationLayer, over: AutomationLayer) {
    under.boundaries = over.boundaries.or(under.boundaries);
    under.landing = over.landing.or(under.landing);
    under.ready_check = over.ready_check.or(under.ready_check);
    if over.green.is_some() {
        under.green = over.green;
    }
    under.hold_ms = over.hold_ms.or(under.hold_ms);
    under.sync = over.sync.or(under.sync);
    under.lander = over.lander.or(under.lander);
}

fn merge_workspaces_layer(under: &mut WorkspacesLayer, over: WorkspacesLayer) {
    if over.root.is_some() {
        under.root = over.root;
    }
    if over.branch_prefix.is_some() {
        under.branch_prefix = over.branch_prefix;
    }
    if over.foreign_base.is_some() {
        under.foreign_base = over.foreign_base;
    }
    if over.shared.is_some() {
        under.shared = over.shared;
    }
    if over.allow_reads.is_some() {
        under.allow_reads = over.allow_reads;
    }
    if over.allow_writes.is_some() {
        under.allow_writes = over.allow_writes;
    }
    if over.publish_interval_ms.is_some() {
        under.publish_interval_ms = over.publish_interval_ms;
    }
    if over.trace_ignore.is_some() {
        under.trace_ignore = over.trace_ignore;
    }
}
