//! One shape for a finding wherever mascc prints one, as compilers and linters print theirs:
//!
//! ```text
//! src/app.py:12:1  high  you changed L12 and main changed L11-13 since your snapshot  [ww]
//!     fix: bring main into your workspace (git merge --autostash main), resolve the overlap, and commit
//! ```
//!
//! and the same findings as SARIF 2.1.0 (`mascc check --format sarif`).

use crate::policy::Policy;
use crate::rules::level_of;
use crate::types::{Finding, Severity};
use serde_json::{json, Map, Value};

/// Where each finding kind is explained.
pub const DOCS_URL: &str = "https://github.com/atemaguer/mascc/blob/main/docs/concepts.md";
const FINDINGS_ANCHOR: &str = "#findings";

/// Short descriptions of the finding kinds, for SARIF rules.
fn kind_description(kind: &str) -> Option<&'static str> {
    Some(match kind {
        "ww" | "write_write" => "Write-write conflict: you and another change edited the same lines; the change that lands first wins.",
        "stale_read" => "Stale read: code you read has changed since you read it.",
        "write_skew" => "Write skew: your code uses a symbol whose signature or return another change modified.",
        "phantom" => "Phantom: a search you ran would now find different files.",
        "dirty_read" => "Dirty read: your code uses another agent's version of a symbol that has not landed.",
        "breaks_callers" => "Your change to a function breaks calls of it on the integration branch.",
        "resting" | "read_version_mismatch" => "Read version: a changed line depends on an interface the integration branch doesn't have.",
        "breach_cross_worktree" => "Isolation breach: an agent touched another workspace's files.",
        "breach_shared_worktree" => "Isolation breach: two agents work in the same workspace.",
        "opaque" => "Coverage: mascc couldn't see what a shell command read.",
        "isolation_violation" => "Isolation violation: an agent touched another workspace's files, or two agents work in the same workspace.",
        _ => return None,
    })
}

fn symbol_names(f: &Finding) -> String {
    let mut seen: Vec<String> = vec![];
    for s in f.symbols.iter().flatten() {
        let mut n = s.as_str();
        if let Some(i) = n.find(" (").filter(|_| n.ends_with(')')) {
            n = &n[..i];
        }
        let n = match n.rfind('[') {
            Some(i) if n.ends_with(']') => n[..i].trim_end(),
            _ => n,
        };
        if !seen.iter().any(|x| x == n) {
            seen.push(n.to_string());
        }
    }
    seen.join(", ")
}

fn callers_list(f: &Finding) -> Option<String> {
    let c = f.callers.as_ref().filter(|c| !c.is_empty())?;
    Some(c.iter().take(3).map(|c| format!("{}:{}", c.path, c.line)).collect::<Vec<_>>().join(", "))
}

/// The fix hint for a finding (one line), or None when its kind has none.
pub fn fix_hint(f: &Finding, target: Option<&str>) -> Option<String> {
    let h = match f.kind.as_str() {
        "ww" | "write_write" => "bring the integration branch into your workspace (git merge --autostash <target>), resolve the overlapping lines, and commit".to_string(),
        "stale_read" if f.precision == "names" && !f.live => return Some(names_stale_hint(f, target.filter(|t| !t.is_empty()).unwrap_or("the target"))),
        "stale_read" => {
            let file = f.path.as_deref().unwrap_or("the file");
            format!(
                "bring <target> in if you haven't (git merge --autostash <target>), read {file} again, then rewrite the lines of your change that use what changed: each line counts as resting on the newest read of {file} before it was written, so re-reading alone does not clear lines written earlier"
            )
        }
        "write_skew" => match callers_list(f) {
            Some(c) => format!("update {c} in your work, or keep the function compatible"),
            None => {
                let n = symbol_names(f);
                format!("update your uses of {} to its new form", if n.is_empty() { "the changed symbol".into() } else { n })
            }
        },
        "phantom" => "run the search again and account for the files it now finds".into(),
        "dirty_read" => format!(
            "wait for {} to land, or change your code to use the integration branch's version",
            f.other.as_ref().and_then(|o| o.txn_id).map(|t| format!("txn #{t}")).unwrap_or_else(|| "the other work".into())
        ),
        "breaks_callers" => format!("update {} in your work, or keep the function compatible", callers_list(f).unwrap_or_else(|| "those calls".into())),
        "resting" | "read_version_mismatch" => format!("re-read {} on the integration branch and update the line", f.def_path.as_deref().unwrap_or("the definition")),
        "breach_cross_worktree" => "work only in your own workspace; use `mascc diff --uncommitted` to see another agent's code".into(),
        "breach_shared_worktree" => "give each agent its own workspace (mascc worktree new)".into(),
        "opaque" => "prefer Read, Grep and Glob over shell commands for reading code, so mascc can see the reads".into(),
        "isolation_violation" => "work only in your own workspace, one agent per workspace; use `mascc diff --uncommitted` to see another agent's code".into(),
        _ => return None,
    };
    Some(match target {
        Some(t) if !t.is_empty() => h.replace("<target>", t),
        _ => h,
    })
}

/// What clears a committed stale read of a file without a parser (precision `names`; si.rs `text_stale`), true for each
/// case: the text rule follows the names the work's lines still refer to, so re-reading the file never clears it.
/// - names listed, high (a Markdown or settings file): change those lines; a line that no longer names what the target
///   removed clears it, whenever it was written;
/// - names listed, below high (code without a parser): it does not block; nothing needs to change unless the lines use
///   what changed;
/// - no name listed: the work refers to nothing the target removed; nothing needs to change.
pub fn names_stale_hint(f: &Finding, target: &str) -> String {
    let names: Vec<String> = f.symbols.iter().flatten().take(3).map(|n| format!("`{n}`")).collect();
    if names.is_empty() {
        return format!("nothing needs to change: your change refers to no name that {target} removed or renamed, so this does not block; check the text if you like");
    }
    let names = names.join(", ");
    if f.severity == Severity::High {
        format!(
            "bring {target} in if you haven't, then change the lines of your change that refer to {names} to what {target} has now; re-reading the file does not clear this, and a line that no longer names them clears it whenever it was written"
        )
    } else {
        format!("this does not block (no parser for this language): if the lines that name {names} use what {target} removed or renamed, update them; otherwise nothing needs to change")
    }
}

/// Where a finding is: its file (or "." for whole-work findings), first line (1 if unknown), column 1.
pub fn location(f: &Finding) -> (String, i64, i64) {
    let line = f.lines.map(|l| l.0).or_else(|| f.callers.as_ref().and_then(|c| c.first()).map(|c| c.line)).unwrap_or(1);
    (f.path.clone().unwrap_or_else(|| ".".into()), line.max(1), 1)
}

/// The message without a leading "<path>: ".
pub fn message_text(f: &Finding) -> &str {
    match &f.path {
        Some(p) if f.message.starts_with(&format!("{p}: ")) => &f.message[p.len() + 2..],
        _ => &f.message,
    }
}

/// Colours a severity's text.
pub type SeverityStyle<'a> = &'a dyn Fn(Severity, &str) -> String;
/// Dims a text.
pub type DimStyle<'a> = &'a dyn Fn(&str) -> String;

/// How diagnostics are drawn.
#[derive(Default)]
pub struct DiagnosticStyle<'a> {
    pub severity: Option<SeverityStyle<'a>>,
    pub dim: Option<DimStyle<'a>>,
    pub indent: &'a str,
    pub target: Option<&'a str>,
    pub verbose: bool,
}

/// `file:line:col  severity  message  [kind]`, then the fix hint indented below.
pub fn diagnostic_lines(f: &Finding, style: &DiagnosticStyle) -> Vec<String> {
    let (p, line, col) = location(f);
    let ind = style.indent;
    let sev = match style.severity {
        Some(s) => s(f.severity, f.severity.as_str()),
        None => f.severity.as_str().to_string(),
    };
    let dim = |s: &str| match style.dim {
        Some(d) => d(s),
        None => s.to_string(),
    };
    let live = if f.live { "live: " } else { "" };
    let mut out = vec![format!("{ind}{p}:{line}:{col}  {sev}  {live}{}  {}", message_text(f), dim(&format!("[{}]", f.kind)))];
    if let Some(h) = fix_hint(f, style.target) {
        out.push(dim(&format!("{ind}    fix: {h}")));
    }
    if style.verbose {
        for d in f.diff.iter().flatten() {
            out.push(dim(&format!("{ind}    {d}")));
        }
    }
    out
}

/// JavaScript's `encodeURI`.
pub fn encode_uri(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b";,/?:@&=+$-_.!~*'()#".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn sarif_level(s: Severity) -> &'static str {
    match s {
        Severity::High => "error",
        Severity::Medium => "warning",
        Severity::Low => "note",
        Severity::Info => "none",
    }
}

/// A SARIF 2.1.0 log with one run: a rule per finding kind, one result per finding.
pub fn sarif_log(findings: &[Finding], root: &str, version: &str, target: Option<&str>, blocking: Option<&dyn Fn(&Finding) -> bool>) -> Value {
    let mut kinds: Vec<&str> = vec![];
    for f in findings {
        if !kinds.contains(&f.kind.as_str()) {
            kinds.push(&f.kind);
        }
    }
    kinds.sort();
    let help = format!("{DOCS_URL}{FINDINGS_ANCHOR}");
    let rules: Vec<Value> = kinds
        .iter()
        .map(|k| json!({"id": k, "name": k, "shortDescription": {"text": kind_description(k).unwrap_or(k)}, "helpUri": help, "help": {"text": format!("See {help}")}}))
        .collect();
    let results: Vec<Value> = findings
        .iter()
        .map(|f| {
            let (p, line, col) = location(f);
            let text = match fix_hint(f, target) {
                Some(h) => format!("{}\nFix: {h}", message_text(f)),
                None => message_text(f).to_string(),
            };
            let mut region = Map::new();
            region.insert("startLine".into(), json!(line));
            region.insert("startColumn".into(), json!(col));
            if let Some((_, end)) = f.lines {
                region.insert("endLine".into(), json!(line.max(end)));
            }
            let mut props = Map::new();
            props.insert("severity".into(), json!(f.severity.as_str()));
            props.insert("txnId".into(), json!(f.txn_id));
            if let Some(b) = blocking {
                props.insert("blocking".into(), json!(b(f)));
            }
            if let Some(s) = &f.symbols {
                props.insert("symbols".into(), json!(s));
            }
            json!({
                "ruleId": f.kind,
                "ruleIndex": kinds.iter().position(|k| *k == f.kind).unwrap_or(0),
                "level": sarif_level(f.severity),
                "message": {"text": text},
                "locations": [{"physicalLocation": {"artifactLocation": {"uri": encode_uri(&p), "uriBaseId": "SRCROOT"}, "region": Value::Object(region)}}],
                "properties": Value::Object(props),
            })
        })
        .collect();
    let base = if root.ends_with('/') { root.to_string() } else { format!("{root}/") };
    json!({
        "$schema": "https://json.schemastore.org/sarif-2.1.0.json",
        "version": "2.1.0",
        "runs": [{
            "tool": {"driver": {"name": "mascc", "informationUri": DOCS_URL, "version": version, "rules": rules}},
            "originalUriBaseIds": {"SRCROOT": {"uri": format!("file://{}", encode_uri(&base))}},
            "results": results,
        }],
    })
}

/// Whether a finding blocks landing under `landing.reject_on` (the rule before 2026-11-17).
pub fn is_blocking(f: &Finding, reject_on: Option<Severity>) -> bool {
    match reject_on {
        None => false,
        Some(_) if f.kind == "opaque" => false,
        Some(r) => f.severity.rank() >= r.rank() && f.severity.rank() > 0,
    }
}

/// The findings that block landing under a policy (`check`'s and `prepare`'s exit code 1). None: an unreadable policy.
pub fn blocking_in(policy: Option<&Policy>) -> impl Fn(&Finding) -> bool + '_ {
    move |f: &Finding| {
        if let Some(p) = policy {
            if !p.landing.validate {
                return false;
            }
        }
        // A finding's own level wins: the landing's validation sets it (a finding the read-version rule replaced is
        // shown at "warn"). Else the policy's level for it.
        f.kind != "opaque"
            && match (&f.level, policy) {
                (Some(l), _) => l == "error",
                (None, Some(p)) => level_of(&p.rules, &f.kind, f.severity, f.direction.as_deref()) == "error",
                (None, None) => is_blocking(f, Some(Severity::High)),
            }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::Caller;

    fn ww() -> Finding {
        let mut f = Finding::new("ww", Severity::High, 3, "src/app.py: you changed L12 and main changed L11-13");
        f.path = Some("src/app.py".into());
        f.lines = Some((12, 14));
        f
    }

    #[test]
    fn text() {
        let lines = diagnostic_lines(&ww(), &DiagnosticStyle { target: Some("main"), ..Default::default() });
        assert_eq!(lines[0], "src/app.py:12:1  high  you changed L12 and main changed L11-13  [ww]");
        assert_eq!(lines[1], "    fix: bring the integration branch into your workspace (git merge --autostash main), resolve the overlapping lines, and commit");
        let mut w = Finding::new("write_skew", Severity::High, 1, "m");
        w.callers = Some(vec![Caller { path: "a.py".into(), line: 4, text: "f()".into() }]);
        assert_eq!(location(&w), (".".into(), 4, 1));
        assert_eq!(fix_hint(&w, None).unwrap(), "update a.py:4 in your work, or keep the function compatible");
        w.callers = None;
        w.symbols = Some(vec!["foo (signature)".into(), "foo (body)".into()]);
        assert_eq!(fix_hint(&w, None).unwrap(), "update your uses of foo to its new form");
        // A stale read says what clears it: main brought in, the file read again, and the lines that use it rewritten.
        let mut s = Finding::new("stale_read", Severity::High, 1, "pkg/geo.py: you read L4 at your snapshot; main has since changed L4");
        s.path = Some("pkg/geo.py".into());
        let h = fix_hint(&s, Some("main")).unwrap();
        assert!(h.starts_with("bring main in if you haven't (git merge --autostash main), read pkg/geo.py again, then rewrite the lines"), "{h}");
        assert!(h.contains("newest read of pkg/geo.py before it was written"), "{h}");
    }

    #[test]
    fn a_names_stale_read_says_what_clears_it_for_each_case() {
        let mut s = Finding::new("stale_read", Severity::High, 1, "docs/cache.md: … — your change refers to `#cache-expiry` (a.md:3), which main removed or renamed");
        s.path = Some("docs/cache.md".into());
        s.precision = "names".into();
        s.symbols = Some(vec!["#cache-expiry".into()]);
        let h = fix_hint(&s, Some("main")).unwrap();
        assert!(h.contains("change the lines of your change that refer to `#cache-expiry` to what main has now"), "{h}");
        assert!(h.contains("re-reading the file does not clear this") && !h.contains("read docs/cache.md again"), "{h}");
        s.severity = Severity::Medium;
        s.path = Some("src/refresh.rs".into());
        let h = fix_hint(&s, Some("main")).unwrap();
        assert!(h.starts_with("this does not block") && h.contains("otherwise nothing needs to change"), "{h}");
        s.symbols = None;
        let h = fix_hint(&s, Some("main")).unwrap();
        assert!(h.starts_with("nothing needs to change: your change refers to no name that main removed or renamed"), "{h}");
    }

    #[test]
    fn sarif() {
        let log = sarif_log(&[ww()], "/repo dir", "0.1.0", Some("main"), Some(&|_| true));
        let r = &log["runs"][0];
        assert_eq!(r["originalUriBaseIds"]["SRCROOT"]["uri"], "file:///repo%20dir/");
        assert_eq!(r["results"][0]["level"], "error");
        assert_eq!(r["results"][0]["locations"][0]["physicalLocation"]["region"]["endLine"], 14);
        assert_eq!(r["results"][0]["properties"]["blocking"], true);
        assert_eq!(r["tool"]["driver"]["rules"][0]["id"], "ww");
    }

    #[test]
    fn blocking() {
        let p = crate::policy::default_policy();
        let b = blocking_in(Some(&p));
        assert!(b(&ww()));
        let mut low = ww();
        low.severity = Severity::Low;
        assert!(!b(&low));
        let none = blocking_in(None);
        assert!(none(&ww()));
    }
}
