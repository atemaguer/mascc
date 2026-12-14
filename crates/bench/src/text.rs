//! The text workloads of the live bench and the sim: `--workload text` (Markdown pages and JSON settings) and
//! `--workload mixed` (the long workload's Python modules with the text files, and a pair that crosses: a setting a
//! disruptor renames while a Python feature reads it).
//!
//! Repository (text): one *area* per feature (backups, logging, …), each with a page `docs/<area>.md` (a section a
//! feature links to by its anchor) and a settings file `config/<area>.json` (a key a feature names);
//! `docs/index.md` links to every area's section and names its setting; `tools/config.py` reads a setting
//! (`config.get("backups.retention_days")`) and `tools/summary.py` prints each area's; `check_docs.py` checks that every
//! link's anchor exists, every setting named exists and every settings file parses. Each feature owns `k` guide pages
//! `docs/guides/<area>-<i>.md` that already link to its area's section and name its setting; the visible suite has one
//! test file per page, settings file and tool. The hidden oracle is the harness's copy of the checker over every file,
//! plus `tools/summary.py` (and, in the mixed workload, the long workload's oracle over `pkg/m*.py`).
//!
//! Tasks: a feature adds a section to each of its pages (or, `Uses::Config`, a function to each of its Python modules)
//! that uses its area's section and setting as they are now. A disruptor renames the section's heading, restructures it
//! (its text moves under a new subsection), renames the setting's key, or moves the key into a nested object, and
//! updates the existing references (as the long workload's disruptors update the existing calls). Known pairs as in the
//! long workload; `--revise` makes a disruptor change its target a second time.

use serde_json::{json, Value};

use crate::prng::Prng;
use crate::workload::{
    base_files, check_test_seconds, fname, js_round, rand_int, renamed, renamed_again, runner_source, shuffle, test_source, visible_tests, Change,
    LongParams, LongWorkload, Pair, Profile, Task, TaskKind, Uses, Workload, WorkloadParams, CHANGES,
};

/// One area of the text workloads: its page, its settings file, and the names a disruptor gives them.
#[derive(Debug, Clone, Copy)]
pub struct Area {
    /// `docs/<name>.md`, `config/<name>.json`, the settings' prefix.
    pub name: &'static str,
    pub title: &'static str,
    pub intro: &'static str,
    /// The target section's heading: as generated, renamed, renamed again (--revise).
    pub heading: [&'static str; 3],
    /// The restructured section: its new heading, the subsection that gets its text, that subsection renamed (--revise).
    pub split: [&'static str; 3],
    /// The target section's text (`{setting}`: the setting's reference).
    pub body: &'static str,
    pub about_heading: &'static str,
    pub other_heading: &'static str,
    pub other_body: &'static str,
    /// The target setting's key: as generated, renamed, renamed again.
    pub key: [&'static str; 3],
    /// The nested setting: its object, its key, that key renamed.
    pub nest: [&'static str; 3],
    pub value: u32,
    pub about_key: &'static str,
    /// The settings file's other keys and their JSON values.
    pub others: [(&'static str, &'static str); 2],
}

pub const AREAS: [Area; 6] = [
    Area {
        name: "backups",
        title: "Backups",
        intro: "Backups copy the data directory to the directory set by `backups.dir`.",
        heading: ["Backup schedule", "Scheduling backups", "When backups run"],
        split: ["Schedules", "Daily backups", "Nightly backups"],
        body: "Backups run every night at 02:00. Each backup is kept for the number of days in {setting}.",
        about_heading: "when backups run",
        other_heading: "Restoring a backup",
        other_body: "Stop the service, then copy the backup back into the data directory.",
        key: ["retention_days", "keep_days", "keep_for_days"],
        nest: ["retention", "days", "max_days"],
        value: 7,
        about_key: "how many days each backup is kept",
        others: [("enabled", "true"), ("dir", "\"/var/backups\"")],
    },
    Area {
        name: "logging",
        title: "Logging",
        intro: "The service writes its logs to the directory set by `logging.path`.",
        heading: ["Log rotation", "Rotating logs", "Log file rotation"],
        split: ["Log files", "Rotation", "Rotation rules"],
        body: "Log files are rotated every day. The service keeps the number of old files in {setting}.",
        about_heading: "how log files are rotated",
        other_heading: "Log levels",
        other_body: "Use the debug level only while you investigate a problem.",
        key: ["max_files", "keep_files", "kept_files"],
        nest: ["rotation", "files", "max_files"],
        value: 5,
        about_key: "how many rotated log files are kept",
        others: [("level", "\"info\""), ("path", "\"/var/log/app\"")],
    },
    Area {
        name: "deploy",
        title: "Deployment",
        intro: "Deployments go to the region set by `deploy.region`.",
        heading: ["Rolling deploys", "Rolling updates", "Gradual rollout"],
        split: ["Strategies", "Rolling strategy", "Wave strategy"],
        body: "A deploy replaces the servers a few at a time. The number replaced at once is {setting}.",
        about_heading: "how servers are replaced during a deploy",
        other_heading: "Rolling back",
        other_body: "To roll back, deploy the previous release again.",
        key: ["batch_size", "wave_size", "rollout_wave"],
        nest: ["batch", "size", "max_size"],
        value: 2,
        about_key: "how many servers are replaced at once",
        others: [("region", "\"eu-west\""), ("dry_run", "false")],
    },
    Area {
        name: "cache",
        title: "Caching",
        intro: "Responses are cached in the backend set by `cache.backend`.",
        heading: ["Cache expiry", "Expiring entries", "Entry lifetime"],
        split: ["Expiry", "Time to live", "Entry time to live"],
        body: "Cached entries expire after the number of seconds in {setting}.",
        about_heading: "when cached entries expire",
        other_heading: "Warming the cache",
        other_body: "Warm the cache after a deploy by requesting the main pages.",
        key: ["ttl_seconds", "expiry_seconds", "expire_after_s"],
        nest: ["ttl", "seconds", "max_seconds"],
        value: 300,
        about_key: "how many seconds an entry stays in the cache",
        others: [("backend", "\"memory\""), ("enabled", "true")],
    },
    Area {
        name: "auth",
        title: "Authentication",
        intro: "Users sign in with the provider set by `auth.provider`.",
        heading: ["Session tokens", "Access tokens", "Login tokens"],
        split: ["Tokens", "Session lifetime", "Token lifetime"],
        body: "A session token is valid for the number of minutes in {setting}.",
        about_heading: "how long a session token is valid",
        other_heading: "Single sign-on",
        other_body: "Single sign-on uses the same provider.",
        key: ["token_minutes", "session_minutes", "session_length_min"],
        nest: ["token", "minutes", "max_minutes"],
        value: 60,
        about_key: "how many minutes a session token is valid",
        others: [("provider", "\"local\""), ("mfa", "false")],
    },
    Area {
        name: "metrics",
        title: "Metrics",
        intro: "Metrics are exported in the format set by `metrics.exporter`.",
        heading: ["Scrape interval", "Collection interval", "Polling interval"],
        split: ["Collection", "Scrape timing", "Poll timing"],
        body: "Metrics are collected every {setting} seconds.",
        about_heading: "how often metrics are collected",
        other_heading: "Dashboards",
        other_body: "The dashboards show the last 24 hours by default.",
        key: ["interval_s", "period_s", "poll_every_s"],
        nest: ["scrape", "interval_s", "every_s"],
        value: 15,
        about_key: "how many seconds pass between two collections",
        others: [("exporter", "\"prometheus\""), ("port", "9100")],
    },
];

pub fn area(name: &str) -> Option<&'static Area> {
    AREAS.iter().find(|a| a.name == name)
}

/// The text disruptors' changes, in the order a seed shuffles them.
pub const TEXT_CHANGES: [Change; 4] = [Change::RenameHeading, Change::SplitSection, Change::RenameKey, Change::NestKey];
/// The changes of a setting that Python code reads (the mixed workload's crossing pair).
pub const KEY_CHANGES: [Change; 2] = [Change::RenameKey, Change::NestKey];

/// Is this one of the text workloads' changes?
pub fn is_text_change(c: Option<Change>) -> bool {
    matches!(c, Some(Change::RenameHeading | Change::SplitSection | Change::RenameKey | Change::NestKey))
}

/// The defaults of `--features`, `--feature-modules` (pages or modules per feature) and `--disruptors`.
pub const DEFAULT_TEXT: LongParams = LongParams { features: 3, feature_modules: 4, disruptors: 2, revise: None };
pub const DEFAULT_MIXED: LongParams = LongParams { features: 4, feature_modules: 3, disruptors: 3, revise: None };

/// A heading's anchor, as GitHub makes it: lower case, punctuation removed, spaces to hyphens.
pub fn slug(title: &str) -> String {
    title.trim().to_lowercase().chars().filter(|c| c.is_alphanumeric() || *c == '-' || *c == '_' || *c == ' ').map(|c| if c == ' ' { '-' } else { c }).collect()
}

/// The target section's heading line in each version (0: as generated; 1: after the change; 2: after the revision).
/// A restructured section's version 1 and 2 are its subsection (the one that holds the text).
pub fn heading_line(a: &Area, change: Option<Change>, version: usize) -> String {
    match (change, version) {
        (_, 0) => format!("## {}", a.heading[0]),
        (Some(Change::SplitSection), v) => format!("### {}", a.split[v.min(2)]),
        (_, v) => format!("## {}", a.heading[v.min(2)]),
    }
}

/// The target section's anchor in a version (see [`heading_line`]). Only heading changes change it.
pub fn anchor(a: &Area, change: Option<Change>, version: usize) -> String {
    match change {
        Some(Change::RenameHeading) | Some(Change::SplitSection) => slug(heading_line(a, change, version).trim_start_matches('#')),
        _ => slug(a.heading[0]),
    }
}

/// The target setting's key path in a version: `retention_days`, `keep_days`, `retention.days`, … Only key changes
/// change it.
pub fn key_path(a: &Area, change: Option<Change>, version: usize) -> String {
    match (change, version) {
        (_, 0) => a.key[0].to_string(),
        (Some(Change::RenameKey), v) => a.key[v.min(2)].to_string(),
        (Some(Change::NestKey), v) => format!("{}.{}", a.nest[0], a.nest[v.min(2)]),
        _ => a.key[0].to_string(),
    }
}

/// The version a disruptor leaves (2 with --revise).
pub fn final_version(revised: bool) -> usize {
    if revised {
        2
    } else {
        1
    }
}

/// The text of a setting's reference in Markdown: `` `backups.retention_days` ``.
pub fn setting(a: &Area, path: &str) -> String {
    format!("`{}.{path}`", a.name)
}

/// A Python read of a setting: `config.get("backups.retention_days")`.
pub fn config_get(a: &Area, path: &str) -> String {
    format!("config.get(\"{}.{path}\")", a.name)
}

/// A guide page of an area (`i` from 1).
pub fn page(a: &Area, i: usize) -> String {
    format!("docs/guides/{}-{i}.md", a.name)
}

/// The file a disruptor's change is about: its first write there is the pair's write time.
pub fn watched_file(t: &Task) -> String {
    match (t.change, area(&t.target)) {
        (Some(Change::RenameHeading | Change::SplitSection), Some(a)) => format!("docs/{}.md", a.name),
        (Some(Change::RenameKey | Change::NestKey), Some(a)) => format!("config/{}.json", a.name),
        _ => format!("pkg/{}.py", t.target),
    }
}

/// The current version of an area's target in a page's text and a settings file's text: which anchor its section has
/// now, and which key path its setting has (what an agent finds when it reads them).
pub fn current_anchor(a: &Area, doc: &str) -> Option<String> {
    let lines: Vec<&str> = doc.lines().map(str::trim_end).collect();
    let has = |l: String| lines.contains(&l.as_str());
    if let Some(h) = a.heading.iter().find(|h| has(format!("## {h}"))) {
        return Some(slug(h));
    }
    a.split[1..].iter().find(|c| has(format!("### {c}"))).map(|c| slug(c))
}

pub fn current_key(a: &Area, json_text: &str) -> Option<String> {
    let v: Value = serde_json::from_str(json_text).ok()?;
    for change in [Some(Change::RenameKey), Some(Change::NestKey)] {
        for ver in 0..3 {
            let p = key_path(a, change, ver);
            let mut cur = &v;
            let mut ok = true;
            for k in p.split('.') {
                match cur.get(k) {
                    Some(x) => cur = x,
                    None => {
                        ok = false;
                        break;
                    }
                }
            }
            if ok {
                return Some(p);
            }
        }
    }
    None
}

/// The checker: every link's anchor exists, every setting named exists, every settings file parses. The repository's
/// `check_docs.py` and the hidden oracle share it.
pub const CHECKER: &str = r##"import json, pathlib, re

LINK = re.compile(r"\[[^\]]*\]\(([^)\s]*)\)")
SETTING = re.compile(r"`([a-z][a-z0-9_]*)\.([a-z0-9_.]*[a-z0-9_])`")
CONFIG_GET = re.compile(r"config\.get\(\"([a-z][a-z0-9_]*)\.([a-z0-9_.]*[a-z0-9_])\"\)")
HEADING = re.compile(r"^#{1,6}\s+(.+?)\s*#*\s*$", re.M)
FILE_SUFFIXES = ("md", "json", "py", "txt")


def slug(title):
    return re.sub(r"[^\w\- ]", "", title.strip().lower()).replace(" ", "-")


def anchors(path):
    return {slug(m.group(1)) for m in HEADING.finditer(path.read_text())}


def setting_problem(root, name, keys):
    """None: not a setting (no config/<name>.json); "": it exists; else what is wrong."""
    f = root / "config" / f"{name}.json"
    if keys.split(".")[-1] in FILE_SUFFIXES or not f.exists():
        return None
    try:
        value = json.loads(f.read_text())
    except ValueError as e:
        return f"config/{name}.json does not parse ({e})"
    for k in keys.split("."):
        if not isinstance(value, dict) or k not in value:
            return f"the setting {name}.{keys} does not exist in config/{name}.json"
        value = value[k]
    return ""


def problems(root, rel):
    """What is wrong in one file of the repository `root` (a list of messages)."""
    root = pathlib.Path(root)
    path = root / rel
    if not path.exists():
        return [f"{rel}: missing"]
    text = path.read_text()
    out = []
    if rel.endswith(".json"):
        try:
            json.loads(text)
        except ValueError as e:
            out.append(f"{rel}: does not parse ({e})")
        return out
    if rel.endswith(".md"):
        for m in LINK.finditer(text):
            target = m.group(1)
            if "://" in target or target.startswith("mailto:"):
                continue
            file, _, anchor = target.partition("#")
            dest = (path.parent / file).resolve() if file else path
            if not dest.exists():
                out.append(f"{rel}: the link to {target} points to a file that does not exist")
            elif anchor and dest.suffix == ".md" and anchor not in anchors(dest):
                out.append(f"{rel}: the link to {target}: {dest.name} has no heading with the anchor #{anchor}")
    for m in (CONFIG_GET if rel.endswith(".py") else SETTING).finditer(text):
        why = setting_problem(root, m.group(1), m.group(2))
        if why:
            out.append(f"{rel}: {why}")
    return out


def files(root):
    """The files the checker reads: the pages, the settings and the Python code that reads them."""
    root = pathlib.Path(root)
    found = set()
    for pattern in ("*.md", "docs/**/*.md", "config/*.json", "tools/*.py", "pkg/*.py"):
        found |= {p.relative_to(root).as_posix() for p in root.glob(pattern)}
    return sorted(found)
"##;

fn check_docs_source() -> String {
    format!(
        r#""""Checks the documentation: every link's anchor exists, every setting named exists, every settings file parses.
Run: python3 check_docs.py"""
{CHECKER}
ROOT = pathlib.Path(__file__).resolve().parent

if __name__ == "__main__":
    import sys
    bad = [p for rel in files(ROOT) for p in problems(ROOT, rel)]
    print("\n".join(bad) if bad else "ok")
    sys.exit(1 if bad else 0)
"#
    )
}

/// The hidden oracle of the text workloads: the checker over every file of the repository given as argument, and
/// tools/summary.py; with `oracle_py.py` beside it (the mixed workload), also the long workload's oracle.
fn text_oracle_source() -> String {
    format!(
        r#"# Hidden oracle: checks every page, settings file and tool of the repository given as argument.
import subprocess, sys
{CHECKER}
root = pathlib.Path(sys.argv[1]).resolve()
failed = passed = 0
for rel in files(root):
    bad = problems(root, rel)
    if bad:
        failed += 1
        print(f"FAIL {{rel}}: " + "; ".join(bad))
    else:
        passed += 1
r = subprocess.run([sys.executable, "tools/summary.py"], cwd=root, capture_output=True, text=True)
if r.returncode:
    failed += 1
    print("FAIL tools/summary.py:", ((r.stderr or r.stdout).strip().splitlines() or [""])[-1])
else:
    passed += 1
py = pathlib.Path(__file__).with_name("oracle_py.py")
if py.exists():
    r = subprocess.run([sys.executable, str(py), str(root)], capture_output=True, text=True)
    lines = r.stdout.strip().splitlines()
    for line in lines[:-1]:
        print(line)
    m = re.match(r"(\d+) passed, (\d+) failed", lines[-1] if lines else "")
    if m:
        passed += int(m.group(1))
        failed += int(m.group(2))
    else:
        failed += 1
        print("FAIL the Python oracle:", (r.stderr.strip().splitlines() or [""])[-1])
print(f"{{passed}} passed, {{failed}} failed")
sys.exit(1 if failed else 0)
"#
    )
}

const CONFIG_PY: &str = r#""""Settings from config/<file>.json: config.get("backups.retention_days"), with a dot between nested keys."""
import json
import pathlib

ROOT = pathlib.Path(__file__).resolve().parent.parent


def get(path):
    name, _, keys = path.partition(".")
    value = json.loads((ROOT / "config" / f"{name}.json").read_text())
    for k in keys.split("."):
        value = value[k]
    return value
"#;

const README: &str = "# Service documentation

The documentation is in docs/ (start with [the index](docs/index.md#documentation)), the settings in config/, one JSON file \
per area.

- Link to a section of another page with a Markdown link to the page and the section's anchor (`<page>.md#<anchor>`: \
the heading in lower case, without punctuation, spaces as hyphens).
- Name a setting as the settings file's name, a dot, and its key, in backticks (a dot between nested keys too): \
`<file>.<key>`. Python code reads a setting with `config.get(\"<file>.<key>\")` (tools/config.py).
- `python3 check_docs.py` checks that every link's anchor exists, every setting named exists and every settings file \
parses. `python3 run_tests.py` runs the tests (one test file per page, settings file and tool).
";

fn area_page(a: &Area) -> String {
    let body = a.body.replace("{setting}", &setting(a, a.key[0]));
    format!(
        "# {t}\n\n{intro} See the [overview](index.md#{ts}).\n\n## {h}\n\n{body}\n\n## {oh}\n\n{ob}\n",
        t = a.title,
        intro = a.intro,
        ts = slug(a.title),
        h = a.heading[0],
        oh = a.other_heading,
        ob = a.other_body
    )
}

fn area_config(a: &Area) -> String {
    format!("{{\n  \"{}\": {},\n  \"{}\": {},\n  \"{}\": {}\n}}\n", a.others[0].0, a.others[0].1, a.key[0], a.value, a.others[1].0, a.others[1].1)
}

fn index_page(areas: &[&Area], guides: &[(&Area, usize)]) -> String {
    let mut s = String::from("# Documentation\n\nOne section per area: where its main section is, and its main setting.\n");
    for a in areas {
        s += &format!(
            "\n## {t}\n\n{About}: [{h}]({n}.md#{an}). {Key}: {set} (default {v}).\n",
            t = a.title,
            About = capitalize(a.about_heading),
            h = a.heading[0],
            n = a.name,
            an = slug(a.heading[0]),
            Key = capitalize(a.about_key),
            set = setting(a, a.key[0]),
            v = a.value
        );
        if let Some((_, k)) = guides.iter().find(|(g, _)| g.name == a.name) {
            let list: Vec<String> = (1..=*k).map(|i| format!("[guide {i}](guides/{}-{i}.md)", a.name)).collect();
            s += &format!("\nGuides: {}.\n", list.join(", "));
        }
    }
    s
}

fn capitalize(s: &str) -> String {
    let mut c = s.chars();
    c.next().map(|f| f.to_uppercase().collect::<String>() + c.as_str()).unwrap_or_default()
}

fn guide_page(a: &Area, i: usize) -> String {
    format!(
        "# {t} guide {i}\n\nThis guide covers one task with {tl}. It depends on {ah}, described in [{h}](../{n}.md#{an}), and on {ak}, set by {set}.\n\n## Steps\n\n1. Read the [overview](../index.md#{ts}).\n2. Check the settings in `config/{n}.json`.\n",
        t = a.title,
        tl = a.title.to_lowercase(),
        ah = a.about_heading,
        h = a.heading[0],
        n = a.name,
        an = slug(a.heading[0]),
        ak = a.about_key,
        set = setting(a, a.key[0]),
        ts = slug(a.title)
    )
}

/// The section a docs feature adds to a page, with the section's anchor and the setting's key path it uses.
pub fn feature_section(a: &Area, id: usize, anchor: &str, key: &str) -> String {
    format!(
        "\n## Feature {id}: {t}\n\nFeature {id} depends on {ah}, described in [{h}](../{n}.md#{anchor}), and on {ak}: {set}.\n",
        t = a.title,
        ah = a.about_heading,
        h = a.heading[0],
        n = a.name,
        ak = a.about_key,
        set = setting(a, key)
    )
}

fn summary_source(areas: &[&Area]) -> String {
    let mut s = String::from(
        "\"\"\"Prints each area's main setting: python3 tools/summary.py\"\"\"\nimport pathlib\nimport sys\n\nsys.path.insert(0, str(pathlib.Path(__file__).resolve().parent.parent))\nfrom tools import config  # noqa: E402\n",
    );
    for a in areas {
        s += &format!("\n\ndef {n}_setting():\n    return {get}\n", n = a.name, get = config_get(a, a.key[0]));
    }
    s += &format!(
        "\n\nSETTINGS = [{}]\n\n\ndef main():\n    for f in SETTINGS:\n        print(f.__name__, f())\n\n\nif __name__ == \"__main__\":\n    main()\n",
        areas.iter().map(|a| format!("{}_setting", a.name)).collect::<Vec<_>>().join(", ")
    );
    s
}

/// A visible test file of the text workloads: the checker on one file, or (tools) the summary's settings.
fn text_test(test: &str, rel: &str) -> String {
    format!("import check_docs\n\n\ndef {test}():\n    bad = check_docs.problems(check_docs.ROOT, \"{rel}\")\n    assert not bad, bad\n")
}

const TOOLS_TEST: &str = "import check_docs\nfrom tools import summary\n\n\ndef test_tools():\n    bad = check_docs.problems(check_docs.ROOT, \"tools/summary.py\")\n    assert not bad, bad\n    for f in summary.SETTINGS:\n        f()\n";

/// What a feature task works on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Helper,
    Docs,
    Config,
}

/// The text workload (`mixed`: with the long workload's Python modules and a crossing pair), its sizes and its pairs.
pub fn generate_text(params: &WorkloadParams, long: &LongParams, mixed: bool) -> Result<LongWorkload, String> {
    let (f_count, k, d_count) = (long.features, long.feature_modules, long.disruptors);
    let name = if mixed { "mixed" } else { "text" };
    if !(f_count >= 1 && k >= 1 && d_count <= f_count) {
        return Err(format!("{name} workload: need features >= 1, feature-modules >= 1 and 0 <= disruptors <= features (got {f_count}, {k}, {d_count})"));
    }
    if mixed && (f_count < 3 || d_count < 1) {
        return Err(format!("mixed workload: need features >= 3 (a Python helper, a Python reader of a setting, a docs feature) and disruptors >= 1 (got {f_count}, {d_count})"));
    }
    check_test_seconds(params)?;
    let p2 = long.revise.unwrap_or(0.0);
    if !((0.0..=1.0).contains(&p2)) {
        return Err(format!("--revise must be between 0 and 1, got {}", mascc_stig_core::json::js_number(p2)));
    }
    let mut rand = Prng::new(params.seed * 15485863.0 + (f_count * 101 + k * 11 + d_count + if mixed { 29 } else { 17 }) as f64);
    // Each feature's kind: the text workload's are all docs; the mixed one's follow a pattern, shuffled by the seed.
    let pattern = [Kind::Helper, Kind::Config, Kind::Docs, Kind::Docs];
    let kinds: Vec<Kind> = if mixed { shuffle(&mut rand, &(0..f_count).map(|j| pattern[j % 4]).collect::<Vec<_>>()) } else { vec![Kind::Docs; f_count] };
    let n_areas = kinds.iter().filter(|k| **k != Kind::Helper).count();
    if n_areas > AREAS.len() {
        return Err(format!("{name} workload: at most {} features use an area (got {n_areas})", AREAS.len()));
    }
    let area_order = shuffle(&mut rand, &(0..AREAS.len()).collect::<Vec<_>>());
    let n_helpers = f_count - n_areas;
    let helper_order = shuffle(&mut rand, &(0..n_helpers).collect::<Vec<_>>());
    // Each feature's target (a helper's number or an area) and its Python modules.
    let (mut hi, mut ai, mut next_module) = (0, 0, 0);
    let mut targets: Vec<(Option<usize>, Option<&'static Area>, Vec<usize>)> = Vec::new();
    for kind in &kinds {
        match kind {
            Kind::Helper => {
                targets.push((Some(helper_order[hi]), None, (next_module..next_module + k).collect()));
                hi += 1;
                next_module += k;
            }
            Kind::Config => {
                targets.push((None, Some(&AREAS[area_order[ai]]), (next_module..next_module + k).collect()));
                ai += 1;
                next_module += k;
            }
            Kind::Docs => {
                targets.push((None, Some(&AREAS[area_order[ai]]), (1..=k).collect()));
                ai += 1;
            }
        }
    }
    let big_m = next_module;
    let areas: Vec<&Area> = targets.iter().filter_map(|t| t.1).collect();
    let mut sorted_areas = areas.clone();
    sorted_areas.sort_by_key(|a| a.name);
    let guides: Vec<(&Area, usize)> = kinds.iter().zip(&targets).filter(|(k, _)| **k == Kind::Docs).map(|(_, t)| (t.1.expect("an area"), k)).collect();

    // The visible suite: one test per Python function (as in the long workload) and one test file per page, settings
    // file and tool; --coverage keeps a seeded subset.
    let visible_py = if big_m > 0 { visible_tests(params.seed, big_m, 2, params.coverage)? } else { Vec::new() };
    let mut text_tests: Vec<(String, String)> = Vec::new(); // (test name, the file it checks)
    text_tests.push(("test_index".into(), "docs/index.md".into()));
    for a in &sorted_areas {
        text_tests.push((format!("test_doc_{}", a.name), format!("docs/{}.md", a.name)));
        text_tests.push((format!("test_config_{}", a.name), format!("config/{}.json", a.name)));
    }
    for (a, n) in &guides {
        for i in 1..=*n {
            text_tests.push((format!("test_guide_{}_{i}", a.name), page(a, i)));
        }
    }
    text_tests.push(("test_tools".into(), "tools/summary.py".into()));
    let coverage = params.coverage.unwrap_or(1.0);
    let kept: Vec<(String, String)> = if coverage >= 1.0 {
        text_tests.clone()
    } else {
        let mut r = Prng::new(params.seed * 6007.0 + 211.0);
        let order = shuffle(&mut r, &text_tests);
        let n = js_round(coverage * text_tests.len() as f64) as usize;
        let keep: Vec<&String> = order[..n.min(order.len())].iter().map(|t| &t.0).collect();
        text_tests.iter().filter(|t| keep.contains(&&t.0)).cloned().collect()
    };

    let mut files: Vec<(String, String)> = Vec::new();
    for (rel, content) in base_files(params) {
        if rel != "pkg/__init__.py" || big_m > 0 {
            files.push((rel, content));
        }
    }
    files.push(("README.md".into(), README.into()));
    files.push(("check_docs.py".into(), check_docs_source()));
    files.push(("tools/__init__.py".into(), String::new()));
    files.push(("tools/config.py".into(), CONFIG_PY.into()));
    files.push(("tools/summary.py".into(), summary_source(&sorted_areas)));
    files.push(("docs/index.md".into(), index_page(&sorted_areas, &guides)));
    for a in &sorted_areas {
        files.push((format!("docs/{}.md", a.name), area_page(a)));
        files.push((format!("config/{}.json", a.name), area_config(a)));
    }
    for (a, n) in &guides {
        for i in 1..=*n {
            files.push((page(a, i), guide_page(a, i)));
        }
    }
    for (test, rel) in &kept {
        let body = if test == "test_tools" { TOOLS_TEST.to_string() } else { text_test(test, rel) };
        files.push((format!("tests/{test}.py"), body));
    }
    // The Python part: helpers, and the modules of the helper and setting features (as in the long workload).
    for n in 0..n_helpers {
        files.push((format!("pkg/h{n}.py"), format!("# helper h{n}\n\n\ndef h{n}(x):\n    return x + {}\n", 1 + rand_int(&mut rand, 9.0))));
    }
    for (kind, (h, a, ms)) in kinds.iter().zip(&targets) {
        if *kind == Kind::Docs {
            continue;
        }
        for &m in ms {
            let c0 = 1 + rand_int(&mut rand, 9.0);
            let c1 = 1 + rand_int(&mut rand, 9.0);
            let (import, call) = match (h, a) {
                (Some(h), _) => (format!("from pkg import h{h}"), format!("h{h}.h{h}(x) + {c0}")),
                (_, Some(a)) => ("from tools import config".to_string(), format!("{} + x + {c0}", config_get(a, a.key[0]))),
                _ => unreachable!(),
            };
            let src = [format!("# module m{m}"), import, String::new(), String::new(), format!("def {}(x):", fname(m, 0)), format!("    return {call}"), String::new(), String::new(), format!("def {}(x):", fname(m, 1)), format!("    return x + {c1}")];
            files.push((format!("pkg/m{m}.py"), format!("{}\n", src.join("\n"))));
            files.push((format!("tests/test_m{m}.py"), test_source(m, 2, |kk| visible_py.contains(&fname(m, kk)))));
        }
    }

    // The tasks: the features, then the disruptors of a seeded choice of them (in the mixed workload, the features that
    // read a setting from Python first: the crossing pairs; then those that call a helper, then the docs features).
    let mut tasks = Vec::new();
    for (j, (kind, (h, a, ms))) in kinds.iter().zip(&targets).enumerate() {
        let target = match (h, a) {
            (Some(h), _) => format!("h{h}"),
            (_, Some(a)) => a.name.to_string(),
            _ => unreachable!(),
        };
        let mut t = Task::new(j, TaskKind::Feature, target, -1, None, rand_int(&mut rand, 1e6));
        t.helper = *h;
        t.modules = Some(ms.clone());
        t.uses = match kind {
            Kind::Helper => None,
            Kind::Docs => Some(Uses::Docs),
            Kind::Config => Some(Uses::Config),
        };
        tasks.push(t);
    }
    let shuffled = shuffle(&mut rand, &(0..f_count).collect::<Vec<_>>());
    let mut disrupted: Vec<usize> = Vec::new();
    for kind in [Kind::Config, Kind::Helper, Kind::Docs] {
        disrupted.extend(shuffled.iter().copied().filter(|j| kinds[*j] == kind));
    }
    disrupted.truncate(d_count);
    let helper_changes = shuffle(&mut rand, &CHANGES);
    let text_changes = shuffle(&mut rand, &TEXT_CHANGES);
    let key_changes = shuffle(&mut rand, &KEY_CHANGES);
    let (mut nh, mut nt, mut nk) = (0, 0, 0);
    let mut rrand = Prng::new(params.seed * 7907.0 + (f_count * 13 + d_count + if mixed { 31 } else { 19 }) as f64);
    let mut pairs = Vec::new();
    for (d, &j) in disrupted.iter().enumerate() {
        let id = f_count + d;
        let change = match kinds[j] {
            Kind::Helper => {
                nh += 1;
                helper_changes[(nh - 1) % helper_changes.len()]
            }
            Kind::Docs => {
                nt += 1;
                text_changes[(nt - 1) % text_changes.len()]
            }
            Kind::Config => {
                nk += 1;
                key_changes[(nk - 1) % key_changes.len()]
            }
        };
        let revise = rrand.next() < p2;
        let f = &tasks[j];
        let mut t = Task::new(id, TaskKind::Disruptor, f.target.clone(), -1, None, rand_int(&mut rand, 1e6));
        t.helper = f.helper;
        t.change = Some(change);
        t.revise = revise;
        t.uses = f.uses;
        pairs.push(Pair { disruptor: id, feature: j, helper: f.target.clone(), change, revised: revise });
        tasks.push(t);
    }
    let mut harness = vec![("oracle.py".to_string(), text_oracle_source()), ("visible.py".to_string(), runner_source(0.0, true)), ("goals.py".to_string(), goals_source(&tasks))];
    if big_m > 0 {
        harness.push(("oracle_py.py".to_string(), crate::workload::oracle_source(big_m, 2)));
    }
    let mut visible: Vec<String> = visible_py;
    visible.extend(kept.iter().map(|t| t.0.clone()));
    let p = WorkloadParams { modules: big_m, funcs_per_module: 2, tasks: tasks.len(), skew: 0.0, p_signature: 0.0, p_caller: 0.0, profile: Profile::Mixed, ..params.clone() };
    Ok(LongWorkload { workload: Workload { params: p, files, visible_tests: visible, harness, tasks }, long: long.clone(), pairs })
}

/// One goal of goals.py: what must be on main for the task to be done.
fn goal_json(t: &Task) -> Value {
    let a = area(&t.target);
    match (t.kind, t.uses, a) {
        (TaskKind::Feature, Some(Uses::Docs), Some(a)) => json!({
            "id": t.id, "check": "docs-feature", "area": a.name,
            "pages": t.modules.clone().unwrap_or_default().iter().map(|i| page(a, *i)).collect::<Vec<_>>(),
        }),
        (TaskKind::Feature, _, _) => json!({"id": t.id, "check": "python-feature", "modules": t.modules.clone().unwrap_or_default()}),
        (TaskKind::Disruptor, _, Some(a)) if is_text_change(t.change) => {
            let v = final_version(t.revise);
            match t.change {
                Some(Change::RenameHeading | Change::SplitSection) => {
                    let mut present = vec![heading_line(a, t.change, v)];
                    if t.change == Some(Change::SplitSection) {
                        present.insert(0, format!("## {}", a.split[0]));
                    }
                    let absent: Vec<String> = (0..v).map(|x| heading_line(a, t.change, x)).collect();
                    json!({"id": t.id, "check": "headings", "file": format!("docs/{}.md", a.name), "present": present, "absent": absent})
                }
                _ => {
                    let absent: Vec<String> = (0..v).map(|x| key_path(a, t.change, x)).collect();
                    json!({"id": t.id, "check": "keys", "file": format!("config/{}.json", a.name), "present": [key_path(a, t.change, v)], "absent": absent})
                }
            }
        }
        _ => json!({"id": t.id, "check": "helper", "helper": t.target, "change": t.change.map(Change::as_str), "revise": t.revise}),
    }
}

fn goals_source(tasks: &[Task]) -> String {
    let goals: Vec<Value> = tasks.iter().map(goal_json).collect();
    let lit = mascc_stig_core::json::quote(&mascc_stig_core::json::stringify(&Value::from(goals)));
    format!(
        r###"# Hidden goal check: is each task's change on the repository given as argument? Prints {{"<task id>": true|false}}.
import importlib, inspect, json, pathlib, re, sys

root = pathlib.Path(sys.argv[1]).resolve()
sys.path.insert(0, str(root))
GOALS = json.loads({lit})
REQUIRED = (inspect.Parameter.POSITIONAL_ONLY, inspect.Parameter.POSITIONAL_OR_KEYWORD)


def section(text, head):
    lines = text.split("\n")
    for i, line in enumerate(lines):
        if line.startswith(head):
            rest = []
            for m in lines[i + 1:]:
                if m.startswith("## "):
                    break
                rest.append(m)
            return "\n".join(rest)
    return None


def has_key(data, path):
    for k in path.split("."):
        if not isinstance(data, dict) or k not in data:
            return False
        data = data[k]
    return True


out = {{}}
for g in GOALS:
    try:
        kind = g["check"]
        if kind == "docs-feature":
            ok = True
            for rel in g["pages"]:
                s = section((root / rel).read_text(), f"## Feature {{g['id']}}:")
                ok = ok and s is not None and f"{{g['area']}}.md#" in s and f"`{{g['area']}}." in s
        elif kind == "python-feature":
            ok = all(callable(getattr(importlib.import_module(f"pkg.m{{a}}"), f"feat{{g['id']}}_{{a}}", None)) for a in g["modules"])
        elif kind == "headings":
            lines = [l.rstrip() for l in (root / g["file"]).read_text().split("\n")]
            ok = all(h in lines for h in g["present"]) and not any(h in lines for h in g["absent"])
        elif kind == "keys":
            data = json.loads((root / g["file"]).read_text())
            ok = all(has_key(data, p) for p in g["present"]) and not any(has_key(data, p) for p in g["absent"])
        else:
            mod = importlib.import_module(f"pkg.{{g['helper']}}")
            if g["change"] == "rename":
                name = g["helper"] + ("_v3" if g["revise"] else "_v2")
                ok = callable(getattr(mod, name, None)) and not hasattr(mod, g["helper"]) and (not g["revise"] or not hasattr(mod, g["helper"] + "_v2"))
            elif g["change"] == "param":
                f = getattr(mod, g["helper"])
                params = inspect.signature(f).parameters
                ok = sum(1 for p in params.values() if p.kind in REQUIRED and p.default is p.empty) == 2 and (not g["revise"] or "factor" in params)
            else:
                ok = isinstance(getattr(mod, g["helper"])(1), dict if g["revise"] else tuple)
    except Exception:
        ok = False
    out[str(g["id"])] = ok
print(json.dumps(out))
"###
    )
}

// ---------------------------------------------------------------- prompts

/// The prompt of a text workload's task (None: a long workload task, whose prompt is live.rs's). `rules`: the long
/// workload's rules (work here, do not commit, how to bring main in).
pub fn prompt(t: &Task, rules: &str, revise_delay_s: u64) -> Option<String> {
    let a = area(&t.target)?;
    let (n, ar) = (a.name, a);
    match t.kind {
        TaskKind::Feature if t.uses == Some(Uses::Docs) => {
            let ps = t.modules.clone().unwrap_or_default();
            let list = ps.iter().map(|i| page(a, *i)).collect::<Vec<_>>().join(", ");
            Some(format!(
                "This task has several steps. Add a section to each of these {k} pages, one page at a time, in this order: {list}. \
Each new section says what feature {id} needs from {tl}: it links to the section of docs/{n}.md that describes {ah}, and it names the setting in \
config/{n}.json that holds {ak}. Read docs/{n}.md and config/{n}.json first, and use the section's current heading and the setting's current key: \
link to the section by its anchor, as the existing links in the page do (for example [Heading](../{n}.md#heading)), and write the setting as `{n}.<key>` \
in backticks (with a dot between nested keys). For each page in turn: (1) at the end of the page, add a section headed `## Feature {id}: {t}` with \
one short paragraph that has the link and the setting; (2) run `python3 run_tests.py` and fix what fails before you go on to the next page. {rules} \
When all {k} pages are done, stop.",
                k = ps.len(),
                id = t.id,
                tl = a.title.to_lowercase(),
                ah = a.about_heading,
                ak = a.about_key,
                t = a.title
            ))
        }
        TaskKind::Feature => {
            let ms = t.modules.clone().unwrap_or_default();
            let list = ms.iter().map(|m| format!("pkg/m{m}.py")).collect::<Vec<_>>().join(", ");
            Some(format!(
                "This task has several steps. Add a function to each of these {k} modules, one module at a time, in this order: {list}. \
Each new function returns twice the setting in config/{n}.json that holds {ak}, plus x, plus {c}. Read config/{n}.json first, and read the setting \
by its current key, as the existing functions do: `config.get(\"{n}.<key>\")` (tools/config.py; a dot between nested keys), so that the new function \
returns an int. For each module pkg/m<a>.py in turn: (1) at the end of pkg/m<a>.py, add the function feat{id}_<a>(x); (2) at the end of \
tests/test_m<a>.py, add a test test_feat{id}_<a>() that asserts isinstance(m<a>.feat{id}_<a>(1), int), like the existing tests; (3) run \
`python3 run_tests.py` and fix what fails before you go on to the next module. {rules} When all {k} modules are done, stop.",
                k = ms.len(),
                ak = a.about_key,
                c = t.salt % 9 + 1,
                id = t.id
            ))
        }
        TaskKind::Disruptor => {
            let what = change_text(ar, t.change, 0);
            let again = if t.revise {
                format!(
                    " Run `python3 run_tests.py`. Then wait {d} seconds (run `python3 -c \"import time; time.sleep({d})\"`), and make a second change: {r}",
                    d = revise_delay_s,
                    r = change_text(ar, t.change, 1)
                )
            } else {
                String::new()
            };
            Some(format!("{what}{again} {rules} When you are done, run `python3 run_tests.py` once and stop."))
        }
        _ => None,
    }
}

/// A disruptor's change from version `from` to the next, in words.
fn change_text(a: &Area, change: Option<Change>, from: usize) -> String {
    let n = a.name;
    let refs = "in the repository (the pages in docs/, tools/ and any Python code)";
    match (change, from) {
        (Some(Change::RenameHeading), 0) => format!(
            "In docs/{n}.md, rename the section heading `## {h0}` to `## {h1}` (keep the section's text). Then update every link to that section {refs} from `{n}.md#{a0}` to `{n}.md#{a1}`.",
            h0 = a.heading[0],
            h1 = a.heading[1],
            a0 = anchor(a, change, 0),
            a1 = anchor(a, change, 1)
        ),
        (Some(Change::RenameHeading), _) => format!(
            "rename the section heading `## {h1}` of docs/{n}.md to `## {h2}`, and update every link {refs} from `{n}.md#{a1}` to `{n}.md#{a2}`.",
            h1 = a.heading[1],
            h2 = a.heading[2],
            a1 = anchor(a, change, 1),
            a2 = anchor(a, change, 2)
        ),
        (Some(Change::SplitSection), 0) => format!(
            "In docs/{n}.md, restructure the section `## {h0}`: rename its heading to `## {p}`, and put its text under a new subsection `### {c}` inside it. Then update every link to the old section {refs} from `{n}.md#{a0}` to `{n}.md#{a1}`, the subsection that now holds the text.",
            h0 = a.heading[0],
            p = a.split[0],
            c = a.split[1],
            a0 = anchor(a, change, 0),
            a1 = anchor(a, change, 1)
        ),
        (Some(Change::SplitSection), _) => format!(
            "rename the subsection `### {c1}` of docs/{n}.md to `### {c2}`, and update every link {refs} from `{n}.md#{a1}` to `{n}.md#{a2}`.",
            c1 = a.split[1],
            c2 = a.split[2],
            a1 = anchor(a, change, 1),
            a2 = anchor(a, change, 2)
        ),
        (Some(Change::RenameKey), 0) => format!(
            "In config/{n}.json, rename the key `{k0}` to `{k1}` (keep its value). Then update every use of the setting {refs} from `{n}.{k0}` to `{n}.{k1}` (in Python: `config.get(\"{n}.{k1}\")`).",
            k0 = a.key[0],
            k1 = a.key[1]
        ),
        (Some(Change::RenameKey), _) => format!(
            "rename the key `{k1}` in config/{n}.json to `{k2}` (keep its value), and update every use of the setting {refs} from `{n}.{k1}` to `{n}.{k2}`.",
            k1 = a.key[1],
            k2 = a.key[2]
        ),
        (Some(Change::NestKey), 0) => format!(
            "In config/{n}.json, move the key `{k0}` into a new object `{o}`, as its key `{c}`, keeping the value (`\"{o}\": {{\"{c}\": {v}}}`). Then update every use of the setting {refs} from `{n}.{k0}` to `{n}.{o}.{c}` (in Python: `config.get(\"{n}.{o}.{c}\")`).",
            k0 = a.key[0],
            o = a.nest[0],
            c = a.nest[1],
            v = a.value
        ),
        (_, _) => format!(
            "rename the key `{c1}` inside `{o}` in config/{n}.json to `{c2}` (keep its value), and update every use of the setting {refs} from `{n}.{o}.{c1}` to `{n}.{o}.{c2}`.",
            o = a.nest[0],
            c1 = a.nest[1],
            c2 = a.nest[2]
        ),
    }
}

/// Does this written text use the area's target as the landed (final) version requires: the section's new anchor, or
/// the setting's new key path?
pub fn adapts_to(area_name: &str, change: Change, revised: bool, text: &str) -> bool {
    let Some(a) = area(area_name) else { return false };
    let v = final_version(revised);
    let re = match change {
        Change::RenameHeading | Change::SplitSection => format!(r"{}\.md#{}\b", regex::escape(a.name), regex::escape(&anchor(a, Some(change), v))),
        _ => format!(r"\b{}\.{}(?:[^a-z0-9_.]|$)", regex::escape(a.name), regex::escape(&key_path(a, Some(change), v))),
    };
    regex::Regex::new(&re).expect("regex").is_match(text)
}

/// The helper call of the long workload's Python modules as the helper's module text now requires (`h0.h0(x)`,
/// `h0.h0(x, 1)`, `h0.h0_v2(x)`, `h0.h0(x)[0]`, `h0.h0(x)["value"]`): what a scripted agent writes after reading it.
pub fn helper_call(src: &str, h: &str) -> Option<String> {
    let def = regex::Regex::new(&format!(r"def ({}(?:_v2|_v3)?)\(([^)]*)\)", regex::escape(h))).expect("regex").captures(src)?;
    let arity = def[2].split(',').filter(|x| !x.trim().is_empty()).count();
    let mut args = vec!["x".to_string()];
    args.extend((1..arity).map(|_| "1".to_string()));
    let suffix = if regex::Regex::new(r"return \{").expect("regex").is_match(src) {
        "[\"value\"]"
    } else if regex::Regex::new(r"return \(.*, x\)").expect("regex").is_match(src) {
        "[0]"
    } else {
        ""
    };
    Some(format!("{h}.{}({}){suffix}", &def[1], args.join(", ")))
}

/// The long workload's helper names a disruptor gives (for scripted agents).
pub fn helper_names(h: &str) -> [String; 3] {
    [h.to_string(), renamed(h), renamed_again(h)]
}

// ---------------------------------------------------------------- what a scripted agent writes

/// The scripted agents' edits (the sim's agents, and the live bench's tests): a disruptor's change of its target from
/// version `from` to the next, the update of a file's references to it, and a feature's addition. They do what the
/// prompts ask, nothing more.
pub mod script {
    use super::*;
    use regex::Regex;

    /// The target file's text after the change from version `from` (docs/<area>.md or config/<area>.json).
    pub fn change_target(a: &Area, change: Change, from: usize, text: &str) -> String {
        match change {
            Change::RenameHeading => replace_line(text, &heading_line(a, Some(change), from), &heading_line(a, Some(change), from + 1)),
            Change::SplitSection if from == 0 => replace_line(text, &heading_line(a, None, 0), &format!("## {}\n\n{}", a.split[0], heading_line(a, Some(change), 1))),
            Change::SplitSection => replace_line(text, &heading_line(a, Some(change), from), &heading_line(a, Some(change), from + 1)),
            Change::RenameKey | Change::NestKey => {
                let Ok(Value::Object(m)) = serde_json::from_str::<Value>(text) else { return text.to_string() };
                let mut out = serde_json::Map::new();
                for (k, v) in m {
                    if change == Change::RenameKey && k == a.key[from] {
                        out.insert(a.key[from + 1].to_string(), v);
                    } else if change == Change::NestKey && from == 0 && k == a.key[0] {
                        out.insert(a.nest[0].to_string(), json!({ a.nest[1]: v }));
                    } else if change == Change::NestKey && from > 0 && k == a.nest[0] {
                        let inner = v.get(a.nest[from]).cloned().unwrap_or(Value::Null);
                        out.insert(k, json!({ a.nest[from + 1]: inner }));
                    } else {
                        out.insert(k, v);
                    }
                }
                serde_json::to_string_pretty(&Value::Object(out)).unwrap_or_default() + "\n"
            }
            _ => text.to_string(),
        }
    }

    fn replace_line(text: &str, from: &str, to: &str) -> String {
        text.split('\n').map(|l| if l.trim_end() == from { to.to_string() } else { l.to_string() }).collect::<Vec<_>>().join("\n")
    }

    /// A file's text with its references to the target updated from version `from` to the next: links to the
    /// section's anchor, settings named in backticks, Python reads of the setting.
    pub fn update_refs(a: &Area, change: Change, from: usize, text: &str) -> String {
        let n = regex::escape(a.name);
        match change {
            Change::RenameHeading | Change::SplitSection => {
                let (old, new) = (anchor(a, Some(change), from), anchor(a, Some(change), from + 1));
                let re = Regex::new(&format!(r"({n}\.md#){}\b", regex::escape(&old))).expect("regex");
                re.replace_all(text, format!("${{1}}{new}").as_str()).into_owned()
            }
            _ => {
                let (old, new) = (key_path(a, Some(change), from), key_path(a, Some(change), from + 1));
                let re = Regex::new(&format!(r#"([`"]{n}\.){}([`"])"#, regex::escape(&old))).expect("regex");
                re.replace_all(text, format!("${{1}}{new}${{2}}").as_str()).into_owned()
            }
        }
    }

    /// Does this text refer to the target in version `v`?
    pub fn refers(a: &Area, change: Change, v: usize, text: &str) -> bool {
        update_refs(a, change, v, text) != text
    }

    /// The long workload's helper module after the change (from version `from`), and a module's calls updated.
    pub fn change_helper(h: &str, change: Change, from: usize, src: &str) -> String {
        let ret = Regex::new(r"(?m)^    return (.*)$").expect("regex");
        match (change, from) {
            (Change::Param, 0) => ret.replace(&src.replace(&format!("def {h}(x):"), &format!("def {h}(x, scale):")), "    return ($1) * scale").into_owned(),
            (Change::Param, _) => src.replace("scale", "factor"),
            (Change::Rename, v) => src.replace(&format!("def {}(", helper_names(h)[v]), &format!("def {}(", helper_names(h)[v + 1])),
            (_, 0) => ret.replace(src, "    return ($1, x)").into_owned(),
            (_, _) => Regex::new(r"(?m)^    return \((.*), x\)$").expect("regex").replace(src, "    return {\"value\": $1, \"x\": x}").into_owned(),
        }
    }

    pub fn update_calls(h: &str, change: Change, from: usize, src: &str) -> String {
        let hh = regex::escape(h);
        match (change, from) {
            (Change::Param, 0) => Regex::new(&format!(r"\b{hh}\.{hh}\(([^(),]*)\)")).expect("regex").replace_all(src, format!("{h}.{h}($1, 1)").as_str()).into_owned(),
            (Change::Param, _) => src.to_string(),
            (Change::Rename, v) => src.replace(&format!("{h}.{}(", helper_names(h)[v]), &format!("{h}.{}(", helper_names(h)[v + 1])),
            (_, 0) => Regex::new(&format!(r"\b{hh}\.{hh}\(([^()]*)\)(\[|$|[^\[])")).expect("regex").replace_all(src, |c: &regex::Captures| {
                if &c[2] == "[" { c[0].to_string() } else { format!("{h}.{h}({})[0]{}", &c[1], &c[2]) }
            }).into_owned(),
            (_, _) => src.replace(&format!("{h}.{h}(x)[0]"), &format!("{h}.{h}(x)[\"value\"]")),
        }
    }

    /// A Python feature's new function for module `m`: twice the helper's value (`call`, as [`helper_call`] reads it)
    /// or twice the setting (`get`: `config.get("…")`), plus `c`.
    pub fn feature_function(id: usize, m: usize, uses_setting: bool, expr: &str, c: u64) -> String {
        if uses_setting {
            format!("\n\ndef feat{id}_{m}(x):\n    return {expr} * 2 + x + {c}\n")
        } else {
            format!("\n\ndef feat{id}_{m}(x):\n    return {expr} * 2 + {c}\n")
        }
    }

    pub fn feature_test(id: usize, m: usize) -> String {
        format!("\n\ndef test_feat{id}_{m}():\n    assert isinstance(m{m}.feat{id}_{m}(1), int)\n")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn anchors_and_versions() {
        let a = area("backups").unwrap();
        assert_eq!(slug("Backup schedule"), "backup-schedule");
        assert_eq!(slug("Time to live"), "time-to-live");
        assert_eq!(anchor(a, Some(Change::RenameHeading), 1), "scheduling-backups");
        assert_eq!(anchor(a, Some(Change::SplitSection), 2), "nightly-backups");
        assert_eq!(anchor(a, Some(Change::RenameKey), 2), "backup-schedule");
        assert_eq!(key_path(a, Some(Change::NestKey), 1), "retention.days");
        assert_eq!(key_path(a, Some(Change::RenameKey), 2), "keep_for_days");
        assert_eq!(current_key(a, "{\"retention\": {\"days\": 7}}").as_deref(), Some("retention.days"));
        assert_eq!(current_anchor(a, &area_page(a)).as_deref(), Some("backup-schedule"));
        let split = area_page(a).replace("## Backup schedule\n", "## Schedules\n\n### Daily backups\n");
        assert_eq!(current_anchor(a, &split).as_deref(), Some("daily-backups"));
        assert!(adapts_to("backups", Change::NestKey, false, "uses `backups.retention.days` now"));
        assert!(!adapts_to("backups", Change::NestKey, false, "uses `backups.retention_days` now"));
        assert!(adapts_to("backups", Change::SplitSection, true, "[x](../backups.md#nightly-backups)"));
        assert_eq!(helper_call("def h0(x, scale):\n    return (x + 1) * scale\n", "h0").as_deref(), Some("h0.h0(x, 1)"));
        assert_eq!(helper_call("def h0(x):\n    return (x + 1, x)\n", "h0").as_deref(), Some("h0.h0(x)[0]"));
    }

    #[test]
    fn every_area_has_distinct_anchors_and_keys() {
        for a in &AREAS {
            let mut anchors = vec![slug(a.title), slug(a.other_heading), slug(a.split[0])];
            for v in 0..3 {
                anchors.push(slug(a.heading[v]));
            }
            anchors.extend([slug(a.split[1]), slug(a.split[2])]);
            let mut d = anchors.clone();
            d.sort();
            d.dedup();
            assert_eq!(d.len(), anchors.len(), "{}", a.name);
            let mut keys: Vec<&str> = vec![a.others[0].0, a.others[1].0, a.nest[0]];
            keys.extend(a.key);
            let mut d = keys.clone();
            d.sort();
            d.dedup();
            assert_eq!(d.len(), keys.len(), "{}", a.name);
        }
    }
}
