//! Phantom detection (spec/findings.md `phantom`). A Grep/Glob is a predicate
//! read: the agent acted on the *set* of matching files. Each recorded predicate is re-evaluated with git at the
//! snapshot base and at the target (or, live, in a peer's workspace), and the result sets compared. Files the work
//! changed itself are excluded.

use crate::{Db, Result};
use mascc_stig_core::types::{Finding, Other, Severity, TxnRow};
use mascc_stig_git::git::{git, git_maybe, sort_js};
use regex::Regex;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::OnceLock;

/// A recorded search (src/analysis/phantoms.ts Predicate).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Predicate {
    /// 'Grep' | 'Glob'
    pub tool: String,
    pub pattern: String,
    /// Workspace-relative search root ('.' = whole workspace).
    pub path: Option<String>,
    pub glob: Option<String>,
    pub r#type: Option<String>,
    pub i: Option<bool>,
    pub multiline: Option<bool>,
    pub output_mode: Option<String>,
}

impl Predicate {
    /// From the resource's `predicate` JSON; None when it isn't a Grep/Glob with a string pattern.
    pub fn from_json(v: &Value) -> Option<Predicate> {
        let tool = v.get("tool")?.as_str()?;
        if tool != "Grep" && tool != "Glob" {
            return None;
        }
        let pattern = v.get("pattern")?.as_str()?;
        let s = |k: &str| v.get(k).and_then(Value::as_str).map(str::to_string);
        let b = |k: &str| v.get(k).and_then(Value::as_bool);
        Some(Predicate {
            tool: tool.into(),
            pattern: pattern.into(),
            path: s("path"),
            glob: s("glob"),
            r#type: s("type"),
            i: b("i"),
            multiline: b("multiline"),
            output_mode: s("output_mode"),
        })
    }

    fn path_str(&self) -> &str {
        self.path.as_deref().unwrap_or("")
    }

    /// The search root as a prefix: '' for the whole workspace, else `dir/`.
    fn root(&self) -> String {
        let p = self.path_str();
        if p == "." || p.is_empty() {
            String::new()
        } else {
            format!("{}/", p.strip_suffix('/').unwrap_or(p))
        }
    }
}

/// Where a predicate is evaluated: at a commit, or in a workspace's files.
#[derive(Debug, Clone, Copy)]
pub enum Where<'a> {
    Commit(&'a str),
    Workspace(&'a mascc_stig_core::Workspace),
}

/// ripgrep `--type` names → globs (the common ones; unknown types make a predicate unevaluable).
fn rg_type(t: &str) -> Option<&'static [&'static str]> {
    Some(match t {
        "py" | "python" => &["*.py", "*.pyi"],
        "js" => &["*.js", "*.mjs", "*.cjs", "*.jsx"],
        "ts" | "typescript" => &["*.ts", "*.tsx", "*.mts", "*.cts"],
        "go" => &["*.go"],
        "rust" => &["*.rs"],
        "java" => &["*.java"],
        "kotlin" => &["*.kt", "*.kts"],
        "c" => &["*.c", "*.h"],
        "cpp" => &["*.cpp", "*.cc", "*.cxx", "*.hpp", "*.hh", "*.h"],
        "rb" | "ruby" => &["*.rb"],
        "php" => &["*.php"],
        "swift" => &["*.swift"],
        "cs" => &["*.cs"],
        "scala" => &["*.scala"],
        "sh" => &["*.sh", "*.bash"],
        "md" | "markdown" => &["*.md", "*.markdown"],
        "json" => &["*.json"],
        "yaml" => &["*.yaml", "*.yml"],
        "toml" => &["*.toml"],
        "html" => &["*.html", "*.htm"],
        "css" => &["*.css", "*.scss", "*.sass"],
        "sql" => &["*.sql"],
        _ => return None,
    })
}

/// `a{b,c}d` → [abd, acd] (nested braces supported).
pub fn expand_braces(glob: &str) -> Vec<String> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"\{([^{}]*)\}").unwrap());
    let Some(m) = re.captures(glob) else { return vec![glob.to_string()] };
    let whole = m.get(0).unwrap();
    m[1].split(',').flat_map(|alt| expand_braces(&format!("{}{}{}", &glob[..whole.start()], alt, &glob[whole.end()..]))).collect()
}

/// fast-glob semantics for the Glob tool: `*` within a segment, `**` across segments, `?`, braces.
pub fn glob_matcher(pattern: &str) -> impl Fn(&str) -> bool {
    let res: Vec<Regex> = expand_braces(pattern)
        .iter()
        .filter_map(|p| {
            let chars: Vec<char> = p.chars().collect();
            let mut re = String::new();
            let mut i = 0;
            while i < chars.len() {
                let c = chars[i];
                if c == '*' && chars.get(i + 1) == Some(&'*') {
                    let slash = chars.get(i + 2) == Some(&'/');
                    re.push_str(if slash { "(?:.*/)?" } else { ".*" });
                    i += if slash { 2 } else { 1 };
                } else if c == '*' {
                    re.push_str("[^/]*");
                } else if c == '?' {
                    re.push_str("[^/]");
                } else {
                    re.push_str(&regex::escape(&c.to_string()));
                }
                i += 1;
            }
            Regex::new(&format!("^{re}$")).ok()
        })
        .collect();
    move |rel: &str| res.iter().any(|r| r.is_match(rel))
}

/// git pathspecs for a Grep predicate's path + glob + type. None if they can't be expressed.
fn grep_pathspecs(p: &Predicate) -> Option<Vec<String>> {
    let root = p.root();
    let mut globs: Vec<String> = vec![];
    if let Some(g) = p.glob.as_deref().filter(|g| !g.is_empty()) {
        globs = expand_braces(g).into_iter().map(|g| if g.contains('/') { g } else { format!("**/{g}") }).collect();
    }
    if let Some(t) = p.r#type.as_deref().filter(|t| !t.is_empty()) {
        let types = rg_type(t)?;
        let type_globs: Vec<String> = types.iter().map(|g| format!("**/{g}")).collect();
        globs = if !globs.is_empty() {
            globs.into_iter().filter(|g| type_globs.iter().any(|tg| g.ends_with(&tg[3..]))).collect()
        } else {
            type_globs
        };
        if globs.is_empty() {
            return None;
        }
    }
    if globs.is_empty() {
        return Some(if root.is_empty() { vec![] } else { vec![root] });
    }
    Some(globs.into_iter().map(|g| format!(":(glob){root}{g}")).collect())
}

/// Matching files (workspace-relative) for a predicate at a commit or in a workspace (through its kind); None if
/// unevaluable.
pub fn evaluate(repo_cwd: &str, p: &Predicate, at: Where<'_>) -> Option<HashSet<String>> {
    if p.tool == "Glob" {
        let root = p.root();
        let listing: Vec<String> = match at {
            Where::Commit(c) => {
                let mut args: Vec<String> = vec!["ls-tree".into(), "-r".into(), "--name-only".into(), c.into(), "--".into()];
                if !root.is_empty() {
                    args.push(root.clone());
                }
                git_maybe(repo_cwd, &args)?.split('\n').filter(|f| !f.is_empty()).map(str::to_string).collect()
            }
            Where::Workspace(w) => crate::workspaces::content(w)?.list_files(&root)?,
        };
        let m = glob_matcher(&p.pattern);
        return Some(listing.into_iter().filter(|f| m(f.get(root.len()..).unwrap_or(""))).collect());
    }
    if p.multiline == Some(true) {
        return None; // git grep has no multiline mode
    }
    let specs = grep_pathspecs(p)?;
    let c = match at {
        Where::Commit(c) => c,
        Where::Workspace(w) => return Some(crate::workspaces::content(w)?.grep(&p.pattern, p.i == Some(true), &specs)?.into_iter().collect()),
    };
    let mut args: Vec<String> = vec!["grep".into(), "-l".into(), "-I".into(), "--no-color".into()];
    if p.i == Some(true) {
        args.push("-i".into());
    }
    args.extend(["-P".into(), "-e".into(), p.pattern.clone()]);
    args.push(c.into());
    args.push("--".into());
    args.extend(specs);
    match git(Path::new(repo_cwd), &args) {
        Ok(out) => {
            let prefix = format!("{c}:");
            Some(out.split('\n').filter(|l| !l.is_empty()).map(|l| l.strip_prefix(&prefix).unwrap_or(l).to_string()).collect())
        }
        Err(e) if e.code == Some(1) => Some(HashSet::new()), // no matches
        Err(_) => None,                                      // bad regex for PCRE, missing commit, …
    }
}

/// A distinct recorded predicate, with the calls that ran it.
#[derive(Debug, Clone, PartialEq)]
pub struct RecordedPredicate {
    pub resource_id: i64,
    pub predicate: Predicate,
    pub call_ids: Vec<i64>,
}

/// The work's distinct repo-scoped predicates, with the calls that ran them.
pub fn txn_predicates(db: &Db, txn: &TxnRow) -> Result<Vec<RecordedPredicate>> {
    let mut stmt = db.conn().prepare(
        "SELECT r.id AS resourceId, r.predicate, a.call_id AS callId
       FROM access a JOIN call c ON c.id = a.call_id JOIN resource r ON r.id = a.resource_id
       WHERE c.txn_id = ? AND a.mode = 'predicate' AND r.kind = 'predicate' AND r.scope = 'repo'
         AND (a.workspace_id IS NULL OR a.workspace_id = ?)
       ORDER BY a.id",
    )?;
    let rows: Vec<(i64, Option<String>, i64)> =
        stmt.query_map(mascc_stig_store::rusqlite::params![txn.id, txn.workspace.id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<std::result::Result<_, _>>()?;
    let mut order: Vec<i64> = vec![];
    let mut by: HashMap<i64, RecordedPredicate> = HashMap::new();
    for (rid, pred, call) in rows {
        let Some(p) = pred.as_deref().and_then(|s| serde_json::from_str::<Value>(s).ok()).and_then(|v| Predicate::from_json(&v)) else { continue };
        let e = by.entry(rid).or_insert_with(|| {
            order.push(rid);
            RecordedPredicate { resource_id: rid, predicate: p, call_ids: vec![] }
        });
        if !e.call_ids.contains(&call) {
            e.call_ids.push(call);
        }
    }
    Ok(order.into_iter().filter_map(|id| by.remove(&id)).collect())
}

pub fn describe_predicate(p: &Predicate) -> String {
    let path = p.path_str();
    let at = if path == "." || path.is_empty() { String::new() } else { format!(" in {path}") };
    let filter: Vec<String> = [
        p.glob.as_deref().filter(|g| !g.is_empty()).map(|g| format!("glob {g}")),
        p.r#type.as_deref().filter(|t| !t.is_empty()).map(|t| format!("type {t}")),
    ]
    .into_iter()
    .flatten()
    .collect();
    let filter = filter.join(", ");
    format!("{} `{}`{at}{}", p.tool, p.pattern, if filter.is_empty() { String::new() } else { format!(" ({filter})") })
}

const MAX_PREDICATES: usize = 200;

fn list_files(fs: &[String]) -> String {
    if fs.len() > 4 {
        format!("{} and {} more", fs[..4].join(", "), fs.len() - 4)
    } else {
        fs.join(", ")
    }
}

/// The other side of a phantom check: the target tip, or a peer's workspace (live).
pub enum Against<'a> {
    Commit { commit: String, label: String, commits_touching: &'a dyn Fn(&str) -> Vec<String> },
    Workspace { workspace: mascc_stig_core::Workspace, label: String, txn_id: i64 },
}

impl Against<'_> {
    fn label(&self) -> &str {
        match self {
            Against::Commit { label, .. } | Against::Workspace { label, .. } => label,
        }
    }
}

pub struct PhantomInput<'a> {
    pub txn: &'a TxnRow,
    pub repo_cwd: &'a str,
    pub base: &'a str,
    pub against: Against<'a>,
    /// Files the work changed itself (excluded from comparison).
    pub write_set: &'a HashSet<String>,
    pub has_writes: bool,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct PhantomResult {
    pub findings: Vec<Finding>,
    pub evaluated: i64,
    pub unevaluable: i64,
}

pub fn phantom_findings(db: &Db, input: &PhantomInput<'_>) -> Result<PhantomResult> {
    let mut preds = txn_predicates(db, input.txn)?;
    preds.truncate(MAX_PREDICATES);
    let mut out = PhantomResult::default();
    for rp in preds {
        let at_base = evaluate(input.repo_cwd, &rp.predicate, Where::Commit(input.base));
        let at_other = evaluate(
            input.repo_cwd,
            &rp.predicate,
            match &input.against {
                Against::Commit { commit, .. } => Where::Commit(commit),
                Against::Workspace { workspace, .. } => Where::Workspace(workspace),
            },
        );
        let (Some(at_base), Some(at_other)) = (at_base, at_other) else {
            out.unevaluable += 1;
            continue;
        };
        out.evaluated += 1;
        let mut added: Vec<String> = at_other.iter().filter(|f| !at_base.contains(*f) && !input.write_set.contains(*f)).cloned().collect();
        let mut removed: Vec<String> = at_base.iter().filter(|f| !at_other.contains(*f) && !input.write_set.contains(*f)).cloned().collect();
        sort_js(&mut added);
        sort_js(&mut removed);
        if added.is_empty() && removed.is_empty() {
            continue;
        }
        let parts: Vec<String> = [
            (!added.is_empty()).then(|| format!("now also matches {}", list_files(&added))),
            (!removed.is_empty()).then(|| format!("no longer matches {}", list_files(&removed))),
        ]
        .into_iter()
        .flatten()
        .collect();
        let (live, other) = match &input.against {
            Against::Workspace { workspace, txn_id, .. } => {
                (true, Other { txn_id: Some(*txn_id), workspace: Some(workspace.locator.clone()), ..Default::default() })
            }
            Against::Commit { commits_touching, .. } => {
                let mut commits: Vec<String> = vec![];
                for f in added.iter().chain(removed.iter()) {
                    for c in commits_touching(f) {
                        if !commits.contains(&c) {
                            commits.push(c);
                        }
                    }
                }
                (false, Other { commits: Some(commits), ..Default::default() })
            }
        };
        let mut f = Finding::new(
            "phantom",
            if input.has_writes { Severity::Medium } else { Severity::Low },
            input.txn.id,
            &format!(
                "your search {} {} in {} — results you acted on were incomplete (phantom); re-run the search after integrating",
                describe_predicate(&rp.predicate),
                parts.join(" and "),
                input.against.label()
            ),
        );
        f.path = added.first().or(removed.first()).cloned();
        f.precision = "file".into();
        f.live = live;
        f.other = Some(other);
        f.call_ids = rp.call_ids.clone();
        out.findings.push(f);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    // test/phantom.test.ts
    #[test]
    fn expand_braces_and_fast_glob_matching() {
        assert_eq!(expand_braces("*.{ts,tsx}"), vec!["*.ts", "*.tsx"]);
        assert_eq!(expand_braces("{a,b}/{c,d}"), vec!["a/c", "a/d", "b/c", "b/d"]);
        let m = glob_matcher("**/*.py");
        assert!(m("a.py") && m("src/a.py") && m("src/x/y.py") && !m("a.pyc"));
        let top = glob_matcher("*.md");
        assert!(top("README.md") && !top("docs/notes.md"), "Glob tool: no slash means top level only");
        assert!(glob_matcher("src/**/*.{ts,tsx}")("src/a/b.tsx"));
    }

    #[test]
    fn describe() {
        let p = Predicate { tool: "Grep".into(), pattern: "foo".into(), path: Some("src".into()), glob: Some("*.ts".into()), r#type: Some("ts".into()), ..Default::default() };
        assert_eq!(describe_predicate(&p), "Grep `foo` in src (glob *.ts, type ts)");
        let q = Predicate { tool: "Glob".into(), pattern: "**/*.py".into(), path: Some(".".into()), ..Default::default() };
        assert_eq!(describe_predicate(&q), "Glob `**/*.py`");
    }

    #[test]
    fn pathspecs() {
        let p = Predicate { tool: "Grep".into(), pattern: "x".into(), path: Some("src/".into()), glob: Some("*.{ts,py}".into()), r#type: Some("py".into()), ..Default::default() };
        assert_eq!(grep_pathspecs(&p), Some(vec![":(glob)src/**/*.py".to_string()]));
        let unknown = Predicate { r#type: Some("zz".into()), ..p.clone() };
        assert_eq!(grep_pathspecs(&unknown), None);
        let bare = Predicate { tool: "Grep".into(), pattern: "x".into(), path: Some(".".into()), ..Default::default() };
        assert_eq!(grep_pathspecs(&bare), Some(vec![]));
    }
}
