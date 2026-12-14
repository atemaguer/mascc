//! Shared pieces of the conformance tests: a small Python package with a helper and its
//! callers, and the landing and check calls the tests make.

use std::path::Path;

use serde_json::Value;

use crate::{argv, cmd, findings_of, git, land as names_land, Sandbox};

/// pkg/geo.py defines area (a helper); pkg/report.py calls it; pkg/price.py has a function whose return value callers use.
pub const GEO: &str = "# geometry\n\n\ndef area(w, h):\n    return w * h\n";
pub const REPORT: &str = "# report\nfrom pkg import geo\n\n\ndef summary(w, h):\n    return \"area \" + str(geo.area(w, h))\n";
pub const PRICE: &str = "# prices\n\n\ndef price(x):\n    return x + 5\n";
pub const SHOP: &str = "# shop\nfrom pkg import price\n\n\ndef label(x):\n    return \"item\"\n";

pub const FILES: &[(&str, &str)] = &[
    ("pkg/__init__.py", ""),
    ("pkg/geo.py", GEO),
    ("pkg/report.py", REPORT),
    ("pkg/price.py", PRICE),
    ("pkg/shop.py", SHOP),
    ("README.md", "# demo\n"),
];

/// area gains a required parameter: a signature change its callers must follow.
pub const AREA_SIG: (&str, &str) = ("def area(w, h):\n    return w * h", "def area(w, h, unit):\n    return w * h * unit");

/// One result of `land --json`.
#[derive(Debug, Clone)]
pub struct LandResult {
    pub code: i32,
    pub result: String,
    pub reason: Option<String>,
    /// The blocking findings: kind, severity, message, path, …
    pub blocking: Vec<Value>,
    /// The whole report.
    pub raw: Value,
}

/// `land --json <args>` in a workspace: its first result.
pub fn land<A: AsRef<str>>(sb: &Sandbox, cwd: impl AsRef<Path>, args: &[A]) -> LandResult {
    let r = sb.mascc(&argv![cmd::LAND, "--json", args], cwd);
    assert!(names_land::exit::ALL.contains(&r.code), "land exited {}: {}{}", r.code, r.stderr, r.stdout);
    let raw: Value = serde_json::from_str(&r.stdout).unwrap_or_else(|_| panic!("land printed no JSON: {}", r.stdout));
    let first = raw["results"].get(0).unwrap_or_else(|| panic!("land printed no result: {}", r.stdout)).clone();
    LandResult {
        code: r.code,
        result: first["result"].as_str().unwrap_or_default().to_string(),
        reason: first["reason"].as_str().map(str::to_string),
        blocking: first["blocking"].as_array().cloned().unwrap_or_default(),
        raw,
    }
}

/// `check --json <args>` findings for this workspace's work (exit 0 or 1).
pub fn check<A: AsRef<str>>(sb: &Sandbox, cwd: impl AsRef<Path>, args: &[A]) -> Vec<Value> {
    findings_of(&sb.json_codes(&argv![cmd::CHECK, args], cwd, &[0, 1]))
}

/// Commit everything in a workspace with plain git (no tool call: no hook sees it); the new HEAD.
pub fn commit_all(cwd: impl AsRef<Path>, message: &str) -> String {
    let cwd = cwd.as_ref();
    git(cwd, &["add", "-A"]);
    git(cwd, &["commit", "-q", "-m", message]);
    git(cwd, &["rev-parse", "HEAD"])
}

/// Whether commit `a` is an ancestor of `b`.
pub fn is_ancestor(cwd: impl AsRef<Path>, a: &str, b: &str) -> bool {
    crate::git_ok(cwd, &["merge-base", "--is-ancestor", a, b])
}

/// No arguments, for [`land`] and [`check`]: `land(&sb, wt, NO_ARGS)`.
pub const NO_ARGS: &[&str] = &[];
