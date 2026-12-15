//! `mascc version [--json]` (spec/cli.md "mascc version"): what this binary is and what a host may depend on in it.
//!
//! `features` names the capabilities a host checks for before it relies on them (SuperTag reads it at a Worklet's
//! start and refuses to attach when one it uses is missing). Each name is stable: documented in docs/install.md with
//! the version that added it, never renamed, never reused for something else. A build without a cargo feature
//! (`awareness`, `board`, `postgres`) leaves out the names that need it.

const USAGE: &str = include_str!("../help/version.txt");

/// The capabilities of this build, sorted, each a stable name (docs/install.md "Features").
pub fn features() -> Vec<&'static str> {
    let mut f: Vec<&'static str> = Vec::new();
    if cfg!(feature = "awareness") {
        f.extend([
            // `workspace attach --no-dir [--root <path>]`: a work in a sandbox mascc can't read; the host supplies state.
            "attach-no-dir",
            // `--content full|metadata` (attach, sync), MASCC_SYNC_CONTENT, the policy's sync.content.
            "content-policy",
            // `mascc events [--since] [--follow]`.
            "events",
            // `mascc findings --task <key> | --all [--attached] [--since <cursor>]`.
            "findings",
            // `findings --all --hosts`: other hosts' works' warnings too.
            "findings-hosts",
            // `land --record <commit> --task <key>`: the host landed the work itself.
            "land-record",
            // `land --record` of a commit the repository lacks yet (with --target and the full id): `pending`.
            "land-record-unknown-commit",
            // `setup --store <dir>`, MASCC_STORE: a store shared by several repositories of one remote, made at its
            // first use.
            "shared-store",
            // `mascc state`: where a work stands against its target.
            "state",
            // `mascc sync --once` and the daemon (transports git and command), `sync export` / `sync apply`.
            "sync",
            // `sync adopt --force`: continue a gone store's host log.
            "sync-adopt",
            // `sync --once --refs-out <dir> --have <commit>,...`: bundles without the remote's history.
            "sync-have",
            // `sync --once --refs-in <bundle|dir>`, `--refs-out <dir>`, `--ack <dir>`: the host moves the refs.
            "sync-refs-in",
            // `sync --once --refs-in <git dir>`: a git directory (bare or not) mirroring the remote's refs.
            "sync-refs-in-git-dir",
            // `--remote-id <id>` (setup, sync), MASCC_REMOTE_ID, `sync remote-id <url>`.
            "sync-remote-id",
            // One task key is one work across hosts: another host's attach continues it; `workspace release --task`.
            "task-handoff",
            // `workspace hold --task` / `workspace resume --task`.
            "workspace-hold",
        ]);
    }
    if cfg!(feature = "board") {
        // `mascc board ...` over the project's socket; `mascc task ...` (tasks and claims); `board serve --listen`
        // over TCP with TLS and tokens.
        f.extend(["board", "board-tasks", "board-tcp"]);
    }
    if cfg!(feature = "postgres") {
        // `board serve --database postgres://...`.
        f.push("board-postgres");
    }
    f.sort_unstable();
    f
}

/// The oldest git mascc runs with, `2.38` (None: a build without awareness runs no git).
fn min_git() -> Option<String> {
    #[cfg(feature = "awareness")]
    {
        let (a, b) = mascc_stig_git::version::MIN;
        Some(format!("{a}.{b}"))
    }
    #[cfg(not(feature = "awareness"))]
    None
}

/// The store's schema version (`PRAGMA user_version` of state.db).
fn store_schema() -> Option<i64> {
    #[cfg(feature = "awareness")]
    {
        Some(mascc_stig_store::SCHEMA_VERSION)
    }
    #[cfg(not(feature = "awareness"))]
    None
}

/// The format of the host logs `mascc sync` exchanges (`mascc-log/1`).
fn log_format() -> Option<&'static str> {
    #[cfg(feature = "awareness")]
    {
        Some(mascc_stig_hooks::log::FORMAT)
    }
    #[cfg(not(feature = "awareness"))]
    None
}

/// The git on PATH: (found, its version, new enough for mascc).
fn git() -> (bool, Option<String>, bool) {
    #[cfg(feature = "awareness")]
    {
        use mascc_stig_git::version;
        if version::git_on_path().is_none() {
            return (false, None, false);
        }
        match version::version() {
            Ok(v) => {
                let ok = v.at_least(version::MIN);
                (true, Some(v.text), ok)
            }
            Err(_) => (true, None, false),
        }
    }
    #[cfg(not(feature = "awareness"))]
    (false, None, false)
}

/// When it was built: RFC 3339 UTC, from the build's epoch (build.rs); None when unknown.
fn built() -> Option<String> {
    let secs: i64 = env!("MASCC_BUILD_EPOCH").parse().ok()?;
    let t = chrono::DateTime::from_timestamp(secs, 0)?;
    Some(t.format("%Y-%m-%dT%H:%M:%SZ").to_string())
}

pub fn json() -> serde_json::Value {
    let (found, git_version, ok) = git();
    serde_json::json!({
        "version": env!("CARGO_PKG_VERSION"),
        "commit": env!("MASCC_BUILD_REV"),
        "built": built(),
        "target": env!("MASCC_BUILD_TARGET"),
        "store_schema": store_schema(),
        "log_format": log_format(),
        "min_git": min_git(),
        "git": { "found": found, "version": git_version, "ok": ok },
        "features": features(),
    })
}

pub fn run(args: &[String]) -> i32 {
    let mut as_json = false;
    for a in args {
        match a.as_str() {
            "--json" => as_json = true,
            "-h" | "--help" => {
                print!("{USAGE}");
                return 0;
            }
            other => {
                let what = if other.starts_with('-') && other != "-" {
                    format!("Unknown option '{other}'")
                } else {
                    format!("Unexpected argument '{other}'. This command does not take positional arguments")
                };
                eprint!("mascc version: {what}\n\n{USAGE}");
                return 1;
            }
        }
    }
    if as_json {
        println!("{}", serde_json::to_string_pretty(&json()).unwrap_or_default());
        return 0;
    }
    let (found, git_version, ok) = git();
    let na = || "-".to_string();
    println!("mascc {} ({})", env!("CARGO_PKG_VERSION"), env!("MASCC_BUILD_REV"));
    println!("built         {}", built().unwrap_or_else(na));
    println!("target        {}", env!("MASCC_BUILD_TARGET"));
    println!("store schema  {}", store_schema().map(|s| s.to_string()).unwrap_or_else(na));
    println!("log format    {}", log_format().map(str::to_string).unwrap_or_else(na));
    if let Some(min) = min_git() {
        let git = match (found, git_version) {
            (false, _) => "none on PATH".to_string(),
            (true, None) => "on PATH, its version unreadable".to_string(),
            (true, Some(v)) => format!("{v} ({})", if ok { "ok" } else { "too old" }),
        };
        println!("git           {git}; mascc needs {min} or newer");
    }
    println!("features      {}", features().join(" "));
    0
}
