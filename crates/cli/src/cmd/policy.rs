//! mascc policy: show the effective policy, test paths against it, write an example file,
//! or validate. Works without `mascc setup`.

use super::out;
use crate::args::{flag, parse_cli, Cli};
use crate::context::{cwd, resolve_context};
use mascc_stig_core::json::pretty;
use mascc_stig_core::policy::{format_duration, load_policy, local_policy_path, repo_policy_path, Policy};
use mascc_stig_core::rules::{preset, RULE_IDS};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

const USAGE: &str = include_str!("../../help/policy.txt");

pub fn run(args: &[String]) -> crate::Result<i32> {
    let p = match parse_cli("policy", args, &[flag("json"), flag("local"), crate::args::string("target")], USAGE, true) {
        Cli::Exit(c) => return Ok(c),
        Cli::Run(p) => p,
    };
    let sub = p.positionals.first().map(String::as_str).unwrap_or("show");
    let rest: Vec<String> = p.positionals.iter().skip(1).cloned().collect();
    let json = p.flag("json");
    let Some(ctx) = resolve_context(&cwd()) else {
        eprintln!("mascc policy: not inside a git repository");
        return Ok(1);
    };
    let (root, common) = (&ctx.repo.workspace_root, &ctx.repo.common_dir);
    if p.has("target") && (sub != "show" || p.str("target") == Some("")) {
        return Ok(usage_error("--target needs a branch and is only valid for show"));
    }
    if sub == "init" {
        if !rest.is_empty() {
            return Ok(usage_error("init takes no arguments"));
        }
        let local = p.flag("local");
        if local && !ctx.is_enabled() {
            eprintln!("mascc policy: not enabled for this repo; run `mascc setup` before `mascc policy init --local`");
            return Ok(1);
        }
        return init(&if local { local_policy_path(common) } else { repo_policy_path(root) }, local);
    }
    if sub == "reload" {
        if !rest.is_empty() {
            return Ok(usage_error("reload takes no arguments"));
        }
        return Ok(reload(&ctx, json));
    }
    if !matches!(sub, "show" | "test" | "validate") {
        return Ok(usage_error(&format!("unknown subcommand '{sub}'")));
    }
    if sub == "test" && rest.is_empty() {
        return Ok(usage_error("test needs at least one path"));
    }
    if sub != "test" && !rest.is_empty() {
        return Ok(usage_error(&format!("{sub} takes no arguments")));
    }
    let resolved = match p.str("target") {
        Some(target) => mascc_stig_check::check::landing_policy(&ctx, &ctx.cwd(), target),
        None => load_policy(Some(root), common),
    };
    let policy = match resolved {
        Ok(p) => p,
        Err(e) => {
            eprintln!("{e}");
            return Ok(2);
        }
    };
    match sub {
        "validate" => {
            out("ok\n");
            Ok(0)
        }
        "show" => {
            if let Some(target) = p.str("target").filter(|_| !json) {
                out(&landing_summary(&ctx, target, &policy));
            }
            out(&if json { format!("{}\n", pretty(&policy.to_json())) } else { show_text(&policy, p.str("target")) });
            Ok(0)
        }
        _ => Ok(test(&policy, root, &rest, json)),
    }
}

pub(super) fn landing_summary(ctx: &mascc_stig_check::RepoContext, target: &str, policy: &Policy) -> String {
    let mut line = format!("policy: {} (target {target}), {} configured checks\n",
        policy.source.as_deref().unwrap_or("built-in defaults"), policy.landing.checks.len());
    let main = mascc_stig_hooks::workspace::main_root(&ctx.repo).unwrap_or_else(|| ctx.repo.workspace_root.clone());
    if repo_policy_path(&main).is_file() {
        match load_policy(Some(&main), &ctx.repo.common_dir) {
            Ok(p) if p.landing.checks == policy.landing.checks => {}
            _ => line.push_str("Warning: the main checkout policy is invalid or its checks differ. Landing uses the committed target and local overrides.\n"),
        }
    }
    line
}

/// Repository default only. Individual workspaces can have their own recorded target.
pub(super) fn repository_summary(ctx: &mascc_stig_check::RepoContext) -> String {
    use mascc_stig_git::target::{integration_target, TargetHints};
    let root = mascc_stig_hooks::workspace::main_root(&ctx.repo).unwrap_or_else(|| ctx.repo.workspace_root.clone());
    let configured = load_policy(Some(&root), &ctx.repo.common_dir).ok().and_then(|p| p.target);
    let Some(target) = integration_target(&ctx.repo, &TargetHints { configured: configured.as_deref(), ..Default::default() }) else {
        return String::new();
    };
    match mascc_stig_check::check::landing_policy(ctx, &ctx.cwd(), &target) {
        Ok(p) => landing_summary(ctx, &target, &p),
        Err(e) => format!("Cannot resolve landing policy: {e}\n"),
    }
}

/// The keys a profile set, short: the delivery levels as one item (`signals.delivery: silent for 11 kinds`).
fn profile_summary(keys: &[String]) -> String {
    let delivery = keys.iter().filter(|k| k.starts_with("signals.delivery.")).count();
    let mut out: Vec<String> = keys.iter().filter(|k| !k.starts_with("signals.delivery.")).cloned().collect();
    if delivery > 0 {
        out.insert(0, format!("signals.delivery (silent for {delivery} kinds: all but refresh and landing)"));
    }
    out.join(", ")
}

/// " (profile)" when the key's value is the profile's.
fn mark(p: &Policy, key: &str) -> &'static str {
    if p.from_profile.iter().any(|k| k == key) {
        " (profile)"
    } else {
        ""
    }
}

/// `mascc policy reload`: read the policy files now, record a change (the `policy` event) and say what changed and
/// when it applies. The same as `mascc serve`'s tick and its `ReloadPolicy`, in this process: the record is the store's.
fn reload(ctx: &mascc_stig_check::RepoContext, json: bool) -> i32 {
    if !ctx.is_enabled() {
        eprintln!("mascc policy: not enabled for this repo; run `mascc setup` first");
        return 1;
    }
    let db = match crate::context::open_store(&ctx.db_path) {
        Ok(db) => db,
        Err(e) => {
            eprintln!("mascc policy: {e}");
            return 1;
        }
    };
    match mascc_stig_sdk::local::reload_policy(&db, ctx, "reload") {
        Ok(r) => {
            out(&if json { format!("{}\n", pretty(&serde_json::to_value(&r).unwrap_or(Value::Null))) } else { format!("{}\n", r.summary) });
            0
        }
        Err(e) => {
            eprintln!("mascc policy: {e}");
            1
        }
    }
}

fn usage_error(msg: &str) -> i32 {
    eprint!("mascc policy: {msg}\n\n{USAGE}");
    1
}

fn reads_source(p: &Policy) -> String {
    let pr = preset(p.isolation).reads;
    if p.landing.reads_source == "preset" {
        format!("(from isolation {})", p.isolation)
    } else if p.landing.reads == pr {
        "(landing.reads, the same as the preset)".into()
    } else {
        format!("(landing.reads: it wins over isolation {}, which checks {pr})", p.isolation)
    }
}

fn show_text(p: &Policy, target: Option<&str>) -> String {
    let a = &p.automation;
    let mut lines = vec![
        format!("source:         {}", p.source.as_deref().unwrap_or("built-in defaults")),
        format!("target:         {}", target.or(p.target.as_deref()).unwrap_or("(auto: main or master)")),
        format!(
            "warn:           {}, at most {} per delivery, uncommitted {}",
            if p.warn.enabled { "enabled" } else { "disabled" },
            p.warn.max_per_delivery,
            if p.warn.uncommitted { "on" } else { "off" }
        ),
        format!("default action: {}", p.default_action),
        format!("lease ttl:      {}", format_duration(p.lease_ttl_ms)),
        format!("boundaries:     {}", a.boundaries),
        format!(
            "landing mode:   {}{}{}",
            a.landing,
            if a.landing != "manual" && a.hold_ms != 0 { format!(", after {}", format_duration(a.hold_ms)) } else { String::new() },
            match a.landing {
                "on-done" => " (lands committed work when a session in its workspace ends)",
                "on-turn" => " (lands committed work when an agent's turn in its workspace ends)",
                _ => "",
            }
        ),
        format!(
            "sync:           {}{}",
            a.sync,
            match a.sync {
                "auto" => " (mascc merges the target into a workspace when a change on it concerns the work there, if the merge is clean)",
                "advise" => " (warnings tell the agent to merge the target)",
                _ => "",
            }
        ),
        format!(
            "shared:         {}{}",
            p.workspaces.shared,
            if p.workspaces.shared == "steer" { " (a second session gets its own workspace)" } else { " (a second session works in the same checkout, with warnings)" }
        ),
    ];
    // The isolation profile's keys: shown when they are not today's defaults.
    if p.profile != "awareness" || !p.from_profile.is_empty() {
        lines.insert(2, format!(
            "profile:        {}{}",
            p.profile,
            if p.from_profile.is_empty() { String::new() } else { format!(" (sets {}; keys a policy sets itself win)", profile_summary(&p.from_profile)) }
        ));
    }
    if a.lander != "agent" || p.profile != "awareness" {
        lines.push(format!("lander:         {}{}{}", a.lander, if a.lander == "harness" { " (the harness lands: the agent is not told to land or commit)" } else { " (the agent is told to run `mascc land`)" }, mark(p, "automation.lander")));
    }
    // automation.owners: what differs for one owner's work.
    for (owner, _) in &a.owners {
        let o = a.for_owner(Some(owner));
        let mut diff = vec![];
        for (k, mine, base) in [("landing", o.landing, a.landing), ("lander", o.lander, a.lander), ("sync", o.sync, a.sync), ("boundaries", o.boundaries, a.boundaries), ("ready_check", o.ready_check, a.ready_check)] {
            if mine != base {
                diff.push(format!("{k} {mine}"));
            }
        }
        if o.hold_ms != a.hold_ms {
            diff.push(format!("hold {}", format_duration(o.hold_ms)));
        }
        if o.green != a.green {
            diff.push("green (its own)".into());
        }
        lines.push(format!("owner {owner}: {}", if diff.is_empty() { "as above".to_string() } else { diff.join(", ") }));
    }
    if p.signals.sync_digest || !p.signals.arrival || p.signals.events != "all" || !p.signals.tier.is_empty() || mascc_stig_core::policy::SIGNAL_KINDS.iter().any(|k| p.signals.level(k) != "tier") {
        lines.push(format!(
            "signals:        {}{}{}{}{}",
            {
                let silent: Vec<&str> = mascc_stig_core::policy::SIGNAL_KINDS.iter().copied().filter(|k| p.signals.level(k) == "silent").collect();
                let mut said = if silent.is_empty() { "every kind by its tier".to_string() } else { format!("silent: {}", silent.join(", ")) };
                if !p.signals.tier.is_empty() {
                    said.push_str(&format!("; tiers: {}", p.signals.tier.iter().map(|(c, l)| format!("{c} {l}")).collect::<Vec<_>>().join(", ")));
                }
                said
            },
            if p.signals.sync_digest { "; sync digest on" } else { "" },
            if p.signals.arrival { "" } else { "; arrival notes off" },
            if p.signals.events == "owners" { "; events: attention to owners" } else { "" },
            if p.from_profile.iter().any(|k| k.starts_with("signals.")) { " (from the profile)" } else { "" }
        ));
    }
    if a.landing != "auto" {
        lines.push(format!(
            "ready check:    {}{}",
            a.ready_check,
            if a.ready_check == "validate" { " (validation and merge; checks run only in `mascc land`)" } else { " (validation, merge and checks)" }
        ));
    }
    let g = &p.landing;
    let c = &g.contention;
    lines.push("landing check:".into());
    lines.push(format!("  validate:     {}", if g.validate { "yes (the rules below decide what blocks)" } else { "no (landing.validate: false)" }));
    if !g.setup.is_empty() {
        lines.push(format!("  setup:        {}", g.setup.join("; ")));
    }
    if !g.checks.is_empty() {
        lines.push(format!("  checks:       {}", g.checks.join("; ")));
    }
    lines.push(format!("  strategy:     {}, timeout {}", g.strategy, format_duration(g.timeout_ms)));
    if !g.conflict_markers || !g.conflict_markers_exempt.is_empty() || p.profile != "awareness" {
        lines.push(format!(
            "  conflict markers: {}{}{}",
            if g.conflict_markers { "rejected" } else { "not checked" },
            if g.conflict_markers && !g.conflict_markers_exempt.is_empty() { format!(", except {}", g.conflict_markers_exempt.join(", ")) } else { String::new() },
            mark(p, "landing.conflict_markers")
        ));
    }
    lines.push(format!("  scope:        {}", g.scope));
    lines.push(format!(
        "  contention:   max wait {}{}",
        format_duration(c.max_wait_ms),
        if c.starvation_after != 0 { format!(", reserve after {} rejections", c.starvation_after) } else { String::new() }
    ));
    lines.push(format!(
        "  validation:   reads {} {}, write-write conflicts {}{}",
        g.reads,
        reads_source(p),
        g.ww,
        if g.reads == "read-set" { String::new() } else { format!(", stale reads {}", g.stale_reads) }
    ));
    lines.push(format!("isolation:      {} (lets through {})", p.isolation, preset(p.isolation).lets));
    lines.push("rules:".into());
    let w = RULE_IDS.iter().map(|id| id.len()).max().unwrap_or(0);
    for (id, r) in &p.rules.0 {
        let o = r.options.to_json();
        let opts: Vec<String> = o.as_object().unwrap().iter().map(|(k, v)| format!("{k} {}", v.as_str().unwrap_or(""))).collect();
        let from = match r.source {
            "preset" => format!("from isolation {}", p.isolation),
            "rules" => "from rules".into(),
            _ => "default".into(),
        };
        lines.push(format!("  {:<w$}  {:<5}  {}  ({from})", id, r.level, opts.join(", ")));
    }
    if p.path_rules.is_empty() {
        lines.push("path rules:     (none)".into());
    } else {
        lines.push("path rules (last match wins):".into());
        for (i, r) in p.path_rules.iter().enumerate() {
            let action = r.on_conflict.map(String::from).unwrap_or_else(|| format!("{} (default)", p.default_action));
            let ttl = r.lease_ttl.clone().unwrap_or_else(|| format!("{} (default)", format_duration(p.lease_ttl_ms)));
            lines.push(format!("  [{i}] {}  →  {action}, ttl {ttl}", r.paths.join(", ")));
        }
    }
    format!("{}\n", lines.join("\n"))
}

/// Workspace-relative, forward-slash form of a path argument; None if it lies outside the workspace.
fn to_rel(root: &Path, arg: &str) -> Option<String> {
    let abs = mascc_stig_core::home::resolve(&cwd().join(arg));
    let abs = std::fs::canonicalize(&abs).unwrap_or_else(|_| match (abs.parent().and_then(|d| std::fs::canonicalize(d).ok()), abs.file_name()) {
        (Some(d), Some(n)) => d.join(n),
        _ => abs.clone(),
    });
    let rel = abs.strip_prefix(root).ok()?;
    let s = rel.to_string_lossy().into_owned();
    (!s.is_empty()).then_some(s)
}

fn test(policy: &Policy, root: &Path, args: &[String], json: bool) -> i32 {
    struct R {
        arg: String,
        path: Option<String>,
        action: &'static str,
        index: Option<usize>,
        ttl: i64,
    }
    let results: Vec<R> = args
        .iter()
        .map(|arg| match to_rel(root, arg) {
            None => R { arg: arg.clone(), path: None, action: "", index: None, ttl: 0 },
            Some(rel) => {
                let e = policy.rule_for(&rel);
                R { arg: arg.clone(), path: Some(rel), action: e.action, index: e.rule_index, ttl: e.lease_ttl_ms }
            }
        })
        .collect();
    if json {
        let v: Vec<Value> = results
            .iter()
            .map(|r| match &r.path {
                None => json!({"arg": r.arg, "path": null, "error": "outside the workspace"}),
                Some(p) => json!({
                    "arg": r.arg, "path": p, "action": r.action, "ruleIndex": r.index,
                    "paths": r.index.map(|i| json!(policy.path_rules[i].paths)).unwrap_or(Value::Null), "leaseTtlMs": r.ttl,
                }),
            })
            .collect();
        out(&format!("{}\n", pretty(&Value::Array(v))));
    } else {
        let w = results.iter().map(|r| crate::format::js_len(r.path.as_deref().unwrap_or(&r.arg))).max().unwrap_or(0);
        for r in &results {
            match &r.path {
                None => out(&format!("{}  {}  outside the workspace\n", crate::format::pad_end("-", 6), crate::format::pad_end(&r.arg, w))),
                Some(p) => {
                    let by = match r.index {
                        None => "default".to_string(),
                        Some(i) => format!("path rule {i} [{}]", policy.path_rules[i].paths.join(", ")),
                    };
                    out(&format!("{}  {}  {by}  ttl {}\n", crate::format::pad_end(r.action, 6), crate::format::pad_end(p, w), format_duration(r.ttl)));
                }
            }
        }
    }
    if results.iter().any(|r| r.path.is_none()) {
        1
    } else {
        0
    }
}

/// The file `mascc policy init` writes; it must pass validation.
pub fn example_policy(local: bool) -> String {
    let header: Vec<&str> = if local {
        vec![
            "Local mascc policy: uncommitted, shared by every workspace of this clone.",
            "Layered on top of the repo policy (.mascc/policy.json): fields set here override it,",
            "and these path rules are appended after the repo path rules, so they win.",
        ]
    } else {
        vec!["mascc conflict policy, committed with the repo. Check it with `mascc policy validate`;", "see what applies to a file with `mascc policy test <path>`."]
    };
    let mut comment: Vec<&str> = header;
    comment.extend([
        "Every field except version is optional; unknown keys are errors.",
        "target: integration branch for `mascc check` and `mascc land` (default: main, else master).",
        "isolation: serializable (every anomaly blocks) | snapshot (snapshot isolation: write-write conflicts and",
        "  dirty reads block; write skew, stale reads, read-version mismatches and phantoms are only reported) |",
        "  read-committed (write-write conflicts and dirty reads block; reads validated against the latest commit).",
        "rules: per finding rule, \"error\" (shown, and blocks the landing) | \"warn\" (shown) | \"off\" (not reported),",
        "  or [level, { options }] as in ESLint; overrides the isolation preset. See docs/configuration.md.",
        "warn.enabled: show agents warnings about parallel work, in their context.",
        "warn.max_per_delivery: warnings per tool call, 1-20.",
        "warn.relevance: auto (symbol for Python, TypeScript and JavaScript, names for every other text file) |",
        "  symbol (only a change that can affect the agent's work: the signature of a function it reads or calls,",
        "  or a function it also changes; other files by lines) | names (a change near lines the agent read or",
        "  changed, or whose words appear in lines it wrote, in any file) | lines (every change to lines it read or changed).",
        "warn.uncommitted: true (warnings end with `mascc diff --uncommitted …`, which shows the other agent's",
        "  uncommitted changes) | false.",
        "default_action: for paths no path rule matches. record (log only) | warn (tell the agent) |",
        "  deny (block the conflicting write) | ask (ask the user).",
        "lease.ttl: how long a piece of work stays open without activity of its session (then it is aborted),",
        "  and how long a deny/ask write lock survives its holder's inactivity: 90s, 30m, 2h, 1d.",
        "path_rules: matched in order, last match wins (like .gitignore). paths are workspace-relative globs:",
        "  * within a path segment, ** any number of segments, ? one character, dir/ everything under dir,",
        "  a glob without a slash matches the file name at any depth (*.sql).",
        "  on_conflict defaults to default_action; a path rule's lease_ttl (its locks' lifetime) to lease.ttl.",
        "automation.boundaries: manual (only your agents' commits) | assisted (also green tests, finished",
        "  subagents and tasks: mascc asks the agent to commit) | autonomous (also turn ends, and mascc commits).",
        "automation.landing: on-done (mascc lands committed work when the session in its workspace ends) |",
        "  manual (mascc reports what is ready; you run `mascc land`) | auto (mascc lands it at every boundary).",
        "workspaces.shared: what happens when a session starts in a checkout where another session works.",
        "  warn (both work there; mascc tells the new agent and warns both about the same files) |",
        "  steer (mascc creates a workspace for the new session and tells the agent to work there).",
        "automation.ready_check: what the background check before landing runs. validate (validation and",
        "  the merge, no checks) | full (also landing.setup and landing.checks, as `mascc land --dry-run`).",
        "automation.sync: auto (mascc merges the target into a workspace when a change on it concerns the",
        "  work there and the merge is clean; this changes the workspace) | advise (warnings tell the agent to merge) | off.",
    ]);
    let mut doc = serde_json::Map::new();
    doc.insert("$comment".into(), json!(comment));
    doc.insert("version".into(), json!(1));
    if !local {
        doc.insert("isolation".into(), json!("serializable"));
        doc.insert("rules".into(), json!({"phantom": "error", "isolation_violation": "error"}));
    }
    doc.insert("warn".into(), json!({"enabled": true, "max_per_delivery": 5, "relevance": "auto"}));
    doc.insert("default_action".into(), json!("warn"));
    doc.insert("lease".into(), json!({"ttl": "30m"}));
    if !local {
        doc.insert("automation".into(), json!({"boundaries": "assisted", "landing": "on-done", "ready_check": "validate", "sync": "auto"}));
    }
    doc.insert(
        "path_rules".into(),
        if local {
            json!([])
        } else {
            json!([
                {"paths": ["migrations/**", "schema/**"], "on_conflict": "deny", "lease_ttl": "1h"},
                {"paths": ["package-lock.json", "*.lock"], "on_conflict": "ask"},
                {"paths": ["docs/"], "on_conflict": "record"},
            ])
        },
    );
    format!("{}\n", pretty(&Value::Object(doc)))
}

fn init(file: &PathBuf, local: bool) -> crate::Result<i32> {
    if let Some(d) = file.parent() {
        std::fs::create_dir_all(d)?;
    }
    match std::fs::OpenOptions::new().write(true).create_new(true).open(file) {
        Ok(mut f) => {
            use std::io::Write;
            f.write_all(example_policy(local).as_bytes())?;
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            eprintln!("mascc policy: {} already exists; not overwriting", file.display());
            return Ok(1);
        }
        Err(e) => return Err(e.into()),
    }
    out(&format!("wrote {}\n", file.display()));
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn examples_are_valid() {
        for local in [false, true] {
            let l = mascc_stig_core::policy::parse_policy_text(&example_policy(local), "example.json").unwrap();
            assert_eq!(l.path_rules.len(), if local { 0 } else { 3 });
        }
    }
}
