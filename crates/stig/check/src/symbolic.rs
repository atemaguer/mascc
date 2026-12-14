//! Symbol-level validation: write skew, plus symbol/facet annotations on line findings.
//!
//! Write skew under SI: T's changed lines use a symbol S, and a concurrent transaction changed S's signature (or
//! removed/renamed S). The write sets need not overlap, so FCW and git's merge both pass, yet the combination is broken.
//!
//! A change of what a function returns counts too, when mascc can tell the shape changed (mascc-stig-lang's
//! `returns_changed`). Then only T's new calls that use the value count (call sites of form `returns`, matched through
//! imports). When T read or was told about the new version, only a call whose value the new shape can't support is.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use indexmap::{IndexMap, IndexSet};
use mascc_stig_core::ranges::Range;
use mascc_stig_core::types::{Finding, Other, Severity, TxnRow};
use mascc_stig_core::Workspace;
use crate::gitcache::{diff_hunks, workspace_hunks};
use mascc_stig_git::git::{git_maybe, parse_hunks, Hunk};
use mascc_stig_lang::callers::{call_sites, callee_changes, change_words, site_list, uses_peer_form, CalleeChange, Form, WorkLines};
use mascc_stig_lang::js::has_ident;
use mascc_stig_lang::livesymbols::{contracts, symbol_diff};
use mascc_stig_lang::parse::{can_parse_source, lang_for, symbols_ready, Lang};
use mascc_stig_lang::references::{AddOpts, Lines, NameRefs, Reader, Resolution};
use mascc_stig_lang::symbols::{describe_touch, extract_symbols, signature_changes, symbols_touching, CodeSymbol, Facet, SignatureChangeKind, SymbolKind};

use crate::compat::{judge_use, judgement_text, severity_of, DefKind, JudgedSeverity, ResolvedUse, UseJudgement, Verdict};

/// A mascc-stig-core range as mascc-stig-lang's (1-based, inclusive; never below 0).
pub fn lang_range(r: Range) -> [usize; 2] {
    [r.0.max(0) as usize, r.1.max(0) as usize]
}

/// A mascc-stig-lang range as mascc-stig-core's.
pub fn core_range(r: [usize; 2]) -> Range {
    (r[0] as i64, r[1] as i64)
}

/// File content at a commit, or None if absent.
pub fn show_at(cwd: impl AsRef<Path>, commit: &str, file: &str) -> Option<String> {
    mascc_stig_git::batch::show(cwd, &format!("{commit}:{file}"))
}

/// A workspace file's text (invalid UTF-8 replaced, as `readFileSync(…, 'utf8')`), read through its kind, or None if it
/// can't be read. A file whose text is in its host's sandbox (a work with no directory: its changed lines and blob
/// ids only) reads as at the work's base: its definitions are judged unchanged (by lines, never as removed).
pub fn read_workspace(ws: &Workspace, file: &str) -> Option<String> {
    match crate::workspaces::content(ws)?.read_text(file) {
        Ok(t) => t,
        Err(_) => mascc_stig_git::hoststate::base_text(ws, file),
    }
}

/// The version a change goes to: a commit, or a workspace's current state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum To {
    Commit(String),
    Workspace(Workspace),
}

impl To {
    /// A file's text in this version (`repo_cwd`: where to run git for a commit).
    pub fn read(&self, repo_cwd: &str, file: &str) -> Option<String> {
        match self {
            To::Commit(c) => show_at(repo_cwd, c, file),
            To::Workspace(w) => read_workspace(w, file),
        }
    }

    /// A NameRefs reader of this version.
    pub fn reader(&self, repo_cwd: &str) -> Reader {
        let to = self.clone();
        let cwd = repo_cwd.to_string();
        Box::new(move |p: &str| to.read(&cwd, p))
    }
}

/// The defining file's two versions, for judging a use (src/compat.ts).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SigTexts {
    pub before: String,
    pub after: Option<String>,
}

/// A signature change (mascc-stig-lang's SignatureChange) in a file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChangedSignature {
    pub qualname: String,
    pub name: String,
    pub kind: SymbolKind,
    pub change: SignatureChangeKind,
    pub before: String,
    pub after: Option<String>,
    /// Range of the definition in the old version.
    pub old_range: Range,
    pub file: String,
    pub texts: Option<SigTexts>,
    /// From the list the work's host reported (a work whose text is not here: `sync.content: metadata`,
    /// spec/distributed.md §7), not from its text: its new signature is unknown here.
    pub reported: bool,
}

/// The symbols `ws`'s host reported for `file` when its text is not here (a work of another host under
/// `sync.content: metadata`: mascc-stig-git `hoststate::FileSymbols`). None: its text is here (judged from it), or
/// nothing was reported.
pub fn reported_symbols(ws: &Workspace, file: &str) -> Option<mascc_stig_git::hoststate::FileSymbols> {
    let c = crate::workspaces::content(ws)?;
    if c.read(file).is_ok() {
        return None;
    }
    mascc_stig_git::hoststate::load(ws)?.file(file)?.symbols.clone()
}

/// The changed signatures a work's host reported for `file` (its base text gives their old signatures).
fn reported_signatures(base_text: &str, lang: Lang, file: &str, sy: &mascc_stig_git::hoststate::FileSymbols) -> Vec<ChangedSignature> {
    let olds = extract_symbols(base_text, lang);
    sy.changed
        .iter()
        .filter_map(|c| {
            let kind: SymbolKind = serde_json::from_value(serde_json::json!(c.kind)).ok()?;
            let before = olds.iter().find(|s| s.qualname == c.qualname).map(|s| s.signature_text.clone()).unwrap_or_else(|| c.qualname.clone());
            Some(ChangedSignature {
                qualname: c.qualname.clone(),
                name: c.name.clone(),
                kind,
                change: if c.change == "removed" { SignatureChangeKind::Removed } else { SignatureChangeKind::Changed },
                before,
                after: None,
                old_range: (c.lines[0], c.lines[1]),
                file: file.to_string(),
                texts: None,
                reported: true,
            })
        })
        .collect()
}

/// Signature changes in `files` between a base commit and either another commit or a workspace's current state.
pub fn changed_signatures<S: AsRef<str>>(repo_cwd: &str, base: &str, files: impl IntoIterator<Item = S>, to: &To) -> Vec<ChangedSignature> {
    let mut out = Vec::new();
    if !symbols_ready() {
        return out;
    }
    for file in files {
        let file = file.as_ref();
        let Some(lang) = lang_for(file) else { continue };
        let Some(before) = show_at(repo_cwd, base, file) else { continue }; // new file: nothing existed to depend on
        if let Some(sy) = match to {
            To::Workspace(w) => reported_symbols(w, file),
            To::Commit(_) => None,
        } {
            out.extend(reported_signatures(&before, lang, file, &sy));
            continue;
        }
        let after = to.read(repo_cwd, file);
        for c in signature_changes(&before, after.as_deref().unwrap_or(""), lang) {
            out.push(ChangedSignature {
                qualname: c.qualname,
                name: c.name,
                kind: c.kind,
                change: c.change,
                before: c.before,
                after: c.after,
                old_range: core_range(c.old_range),
                file: file.to_string(),
                texts: Some(SigTexts { before: before.clone(), after: after.clone() }),
                reported: false,
            });
        }
    }
    out
}

/// A change of what a function returns (and nothing else about its signature), with the defining file's two versions.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChangedReturn {
    pub change: CalleeChange,
    pub before: String,
    pub after: String,
}

/// Changes of what top-level functions return in `files`, from a base commit to a commit or a workspace.
pub fn changed_returns<S: AsRef<str>>(repo_cwd: &str, base: &str, files: impl IntoIterator<Item = S>, to: &To) -> Vec<ChangedReturn> {
    let mut out = Vec::new();
    if !symbols_ready() {
        return out;
    }
    for file in files {
        let file = file.as_ref();
        let Some(lang) = lang_for(file) else { continue };
        let Some(before) = show_at(repo_cwd, base, file) else { continue };
        let Some(after) = to.read(repo_cwd, file) else { continue };
        for c in callee_changes(file, &symbol_diff(&before, &after, lang).unwrap_or_default()) {
            if c.returns && c.params.is_none() && !c.removed {
                out.push(ChangedReturn { change: c, before: before.clone(), after: after.clone() });
            }
        }
    }
    out
}

/// What `name` returns in a version of a file (its return statements and signature), to tell whether T saw the new one.
pub fn return_contract(content: Option<&str>, file: &str, name: &str) -> Option<String> {
    let lang = lang_for(file)?;
    let content = content?;
    let cs = contracts(content, lang)?;
    let c = cs.get(name)?;
    Some(format!("{}\n{}", c.sig, c.returns))
}

fn fmt(r: Option<Range>) -> String {
    match r {
        None => "the file".into(),
        Some((a, b)) if a == b => format!("L{a}"),
        Some((a, b)) => format!("L{a}-{b}"),
    }
}

fn short(oid: &str) -> &str {
    &oid[..oid.len().min(7)]
}

/// One concurrent signature change, with who made it. `seen`: T was told about the new version; then only the uses the
/// new signature can't take count: a use of a removed or renamed name, or a call the judgement says breaks.
#[derive(Clone, Debug)]
pub struct SkewChange {
    pub change: ChangedSignature,
    pub other: Option<Other>,
    pub live: bool,
    pub who: String,
    pub seen: bool,
}

/// One concurrent change of what a function returns, with who made it. `seen`: T read, or was told about, the new
/// version; then only calls whose value the new shape can't support count.
#[derive(Clone, Debug)]
pub struct SkewReturn {
    pub change: ChangedReturn,
    pub other: Option<Other>,
    pub live: bool,
    pub who: String,
    pub seen: bool,
}

pub struct WriteSkewInput<'a> {
    pub txn: &'a TxnRow,
    pub repo_cwd: &'a str,
    /// T's snapshot base.
    pub base: &'a str,
    /// Files T changed relative to base (per git).
    pub write_set: &'a [String],
    /// Concurrent signature changes, with who made them.
    pub changes: Vec<SkewChange>,
    /// Concurrent changes of what a function returns.
    pub returns: Vec<SkewReturn>,
    pub call_ids_for: &'a dyn Fn(&str) -> Vec<i64>,
}

fn rank(j: &UseJudgement) -> u8 {
    if j.verdict == Verdict::Breaks {
        3
    } else {
        match severity_of(j) {
            Some(JudgedSeverity::High) => 2,
            Some(JudgedSeverity::Medium) => 1,
            None => 0,
        }
    }
}

/// The lines of T's range `r` that name `name`, judged against the concurrent change (src/compat.ts): the worst of
/// them, None when it can't be judged (a function: write skew keeps its own rule).
fn judge_range(c: &ChangedSignature, file: &str, content: &str, r: Range, name: &str) -> Option<UseJudgement> {
    let texts = c.texts.as_ref()?;
    if c.qualname.contains('.') {
        return None;
    }
    let text: Vec<&str> = content.split('\n').collect();
    let mut judged: Option<UseJudgement> = None;
    let mut l = r.0;
    while l <= r.1 {
        let line = if l >= 1 { text.get((l - 1) as usize).copied().unwrap_or("") } else { "" };
        if has_ident(line, name) {
            let j = judge_use(&c.file, Some(&texts.before), texts.after.as_deref(), &c.qualname, &ResolvedUse::new(file, content, l as usize));
            // A function keeps write skew's own judgement, unless only its comments changed.
            if j.kind == DefKind::Function && !j.cosmetic {
                return None;
            }
            if judged.as_ref().is_none_or(|p| rank(&j) > rank(p)) {
                judged = Some(j);
            }
        }
        l += 1;
    }
    judged
}

/// Does T's use of a changed symbol in `r` fit only the old version (so it breaks on the new one)? A use of a removed or
/// renamed name does; else the judgement of the use, or for a function, its calls against the two parameter lists
/// (`uses_peer_form` with the old version as the "peer"). False when mascc can't tell.
fn fits_only_old(c: &ChangedSignature, judged: Option<&UseJudgement>, file: &str, content: &str, r: Range) -> bool {
    if c.change == SignatureChangeKind::Removed {
        return true;
    }
    if let Some(j) = judged {
        return j.verdict == Verdict::Breaks;
    }
    let Some(texts) = c.texts.as_ref() else { return false };
    let lines: HashSet<usize> = (r.0.max(1)..=r.1).map(|l| l as usize).collect();
    let work = [WorkLines { path: file, content, lines: &lines }];
    uses_peer_form(&c.file, texts.after.as_deref(), Some(&texts.before), &c.name, &work, false, &crate::compat::type_use_judge) == Some(true)
}

fn clip70(t: &str) -> String {
    crate::compat::clip(t, 70)
}

/// T's changed lines (new side, workspace coordinates) that reference a concurrently changed symbol.
pub fn write_skew_findings(input: &WriteSkewInput) -> Vec<Finding> {
    if !symbols_ready() || (input.changes.is_empty() && input.returns.is_empty()) {
        return Vec::new();
    }
    let (txn, repo_cwd, base) = (input.txn, input.repo_cwd, input.base);
    let mut by_name: IndexMap<&str, Vec<&SkewChange>> = IndexMap::new();
    for c in &input.changes {
        by_name.entry(c.change.name.as_str()).or_default().push(c);
    }
    // Symbols T itself redefined: T is reconciling those, not depending on the old version.
    let wt = To::Workspace(txn.workspace.clone());
    let mine: HashSet<String> = changed_signatures(repo_cwd, base, input.write_set, &wt).into_iter().map(|c| format!("{}:{}", c.file, c.qualname)).collect();
    let mut out: Vec<Finding> = Vec::new();
    for file in input.write_set {
        let Some(_lang) = lang_for(file) else { continue };
        let Some(content) = read_workspace(&txn.workspace, file) else { continue };
        let hunks: Vec<Hunk> = workspace_hunks(&txn.workspace, base, file).into_iter().filter(|h| h.new.1 >= h.new.0).collect();
        let created = show_at(repo_cwd, base, file).is_none();
        let ranges: Vec<Range> = if created { vec![(1, (content.split('\n').count() as i64).max(1))] } else { hunks.iter().map(|h| h.new).collect() };
        if ranges.is_empty() {
            continue;
        }
        for &r in &ranges {
            // Only uses that resolve to the changed symbol (src/analysis/references.ts).
            let mut refs = NameRefs::new(Some(wt.reader(repo_cwd)));
            let lr = [lang_range(r)];
            refs.add(file, &content, Lines::Ranges(&lr), AddOpts::default());
            for (name, list) in &by_name {
                if !refs.spells(name) {
                    continue;
                }
                for c in list {
                    if mine.contains(&format!("{}:{}", c.change.file, c.change.qualname)) {
                        continue;
                    }
                    let def_text = show_at(repo_cwd, base, &c.change.file);
                    if refs.resolves(&c.change.file, &c.change.qualname, &[def_text.as_deref()]) != Resolution::Yes {
                        continue;
                    }
                    let judged = judge_range(&c.change, file, &content, r, name);
                    if judged.as_ref().is_some_and(|j| j.verdict == Verdict::Compatible) {
                        continue;
                    }
                    if c.seen && !fits_only_old(&c.change, judged.as_ref(), file, &content, r) {
                        continue; // told about the new signature: a use mascc can't show to be broken may be written for it
                    }
                    // A change its host reported (its text is not here): the use can't be judged against the new signature.
                    let severity = if c.change.reported { Severity::Medium } else { judged.as_ref().and_then(severity_of).map(JudgedSeverity::severity).unwrap_or(Severity::High) };
                    let sym = format!("{} (signature)", c.change.qualname);
                    if let Some(existing) =
                        out.iter_mut().find(|f| f.path.as_deref() == Some(file.as_str()) && f.symbols.as_ref().and_then(|s| s.first()) == Some(&sym) && f.live == c.live)
                    {
                        let l = existing.lines.unwrap_or(r);
                        existing.lines = Some((l.0.min(r.0), l.1.max(r.1)));
                        if severity == Severity::High {
                            existing.severity = Severity::High;
                        }
                        continue;
                    }
                    let what = if c.change.reported {
                        let how = if c.change.change == SignatureChangeKind::Removed { "removed or renamed" } else { "changed the signature of" };
                        format!("{how} {} (`{}`; as its host reports it: its new code is not on this machine)", c.change.qualname, clip70(&c.change.before))
                    } else if c.change.change == SignatureChangeKind::Removed {
                        format!("removed or renamed {} (`{}`)", c.change.qualname, clip70(&c.change.before))
                    } else {
                        format!("changed {}'s signature (`{}` → `{}`)", c.change.qualname, clip70(&c.change.before), clip70(c.change.after.as_deref().unwrap_or("")))
                    };
                    let message = match &judged {
                        Some(j) if !j.use_.is_empty() && j.kind != DefKind::Function && j.kind != DefKind::Other => {
                            format!("{file} {}: {} (write skew)", fmt(Some(r)), judgement_text(j, &format!("{} ({})", c.who, c.change.file), "your change"))
                        }
                        _ => format!(
                            "{file} {}: your change uses {name}, but {} {what} in {} — update your code to the new signature; git can merge this cleanly and still leave broken code (write skew)",
                            fmt(Some(r)),
                            c.who,
                            c.change.file
                        ),
                    };
                    let mut f = Finding::new("write_skew", severity, txn.id, &message);
                    f.direction = Some("incoming".into());
                    f.diff = judged.as_ref().and_then(|j| j.diff.clone());
                    f.path = Some(file.clone());
                    f.lines = Some(r);
                    f.other_lines = Some(c.change.old_range);
                    // Judged from the names its host reported, not from its text.
                    f.precision = if c.change.reported { "names" } else { "symbol" }.into();
                    f.live = c.live;
                    f.other = c.other.clone();
                    f.call_ids = (input.call_ids_for)(file);
                    f.symbols = Some(vec![sym]);
                    out.push(f);
                }
            }
        }
        out.extend(return_skew(input, file, &content, &ranges));
    }
    out
}

/// T's new calls in `file` (its changed `ranges`) that use the value of a function whose return a concurrent change changed.
fn return_skew(input: &WriteSkewInput, file: &str, content: &str, ranges: &[Range]) -> Vec<Finding> {
    let mut out: Vec<Finding> = Vec::new();
    if input.returns.is_empty() {
        return out;
    }
    let mut lines: HashSet<usize> = HashSet::new();
    for &(a, b) in ranges {
        let mut l = a;
        while l <= b {
            if l >= 0 {
                lines.insert(l as usize);
            }
            l += 1;
        }
    }
    for r in &input.returns {
        let c = &r.change.change;
        let def_lang = lang_for(&c.file);
        // T changed the function itself: it is reconciling it, not depending on the old version.
        if input.write_set.contains(&c.file) {
            let base = show_at(input.repo_cwd, input.base, &c.file);
            let mine = read_workspace(&input.txn.workspace, &c.file);
            if let (Some(lang), Some(base)) = (def_lang, base) {
                if symbol_diff(&base, mine.as_deref().unwrap_or(""), lang).unwrap_or_default().iter().any(|x| x.name == c.name && !x.qualname.contains('.')) {
                    continue;
                }
            }
        }
        let sites: Vec<_> = call_sites(file, content, c, &[Some(&r.change.before), Some(&r.change.after)], Some(&lines))
            .into_iter()
            .filter(|s| s.form == Form::Returns && (!r.seen || s.clash))
            .collect();
        if sites.is_empty() {
            continue;
        }
        let sym = format!("{} (returns)", c.name);
        if out.iter().any(|f| f.symbols.as_ref().and_then(|s| s.first()) == Some(&sym) && f.live == r.live) {
            continue;
        }
        let span: Range = (sites[0].line as i64, sites[sites.len() - 1].line as i64);
        let list: Vec<(String, usize)> = sites.iter().map(|s| (s.path.clone(), s.line)).collect();
        let message = format!(
            "{file} {}: your change uses the value {} returns{}, but {} {} in {} — update your code to the new return value; git can merge this cleanly and still leave broken code (write skew)",
            fmt(Some(span)),
            c.name,
            if sites.len() > 1 { format!(" ({})", site_list(&list, 3)) } else { String::new() },
            r.who,
            change_words(c),
            c.file
        );
        let mut f = Finding::new("write_skew", Severity::High, input.txn.id, &message);
        f.direction = Some("incoming".into());
        f.path = Some(file.to_string());
        f.lines = Some(span);
        f.other_lines = def_lang.and_then(|l| contracts(&r.change.before, l)).and_then(|cs| cs.get(&c.name).map(|x| core_range(x.range)));
        f.precision = "symbol".into();
        f.live = r.live;
        f.other = r.other.clone();
        f.call_ids = (input.call_ids_for)(file);
        f.symbols = Some(vec![sym]);
        f.def_path = Some(c.file.clone());
        out.push(f);
    }
    out
}

/// Concurrent work to scan for new uses: committed (base → target commit) or a peer's workspace (live).
#[derive(Clone, Debug)]
pub struct ReverseOther {
    pub files: Vec<String>,
    pub from: String,
    pub to: To,
    pub other: Option<Other>,
    pub live: bool,
    pub who: String,
}

pub struct ReverseSkewInput<'a> {
    pub txn: &'a TxnRow,
    pub repo_cwd: &'a str,
    pub base: &'a str,
    /// Files T changed relative to base.
    pub write_set: &'a [String],
    pub others: Vec<ReverseOther>,
    pub call_ids_for: &'a dyn Fn(&str) -> Vec<i64>,
}

/// The reverse direction: T changed or removed S's signature, while a concurrent transaction added or changed code
/// that *uses* S. After both land, those calls are broken.
pub fn reverse_write_skew_findings(input: &ReverseSkewInput) -> Vec<Finding> {
    if !symbols_ready() {
        return Vec::new();
    }
    let mine = changed_signatures(input.repo_cwd, input.base, input.write_set, &To::Workspace(input.txn.workspace.clone()));
    if mine.is_empty() {
        return Vec::new();
    }
    let mut names: IndexMap<&str, &ChangedSignature> = IndexMap::new();
    for c in &mine {
        names.insert(c.name.as_str(), c);
    }
    let mut out: Vec<Finding> = Vec::new();
    // Which `others` entry each finding came from (the TypeScript build compares the `other` objects by identity).
    let mut from_other: Vec<usize> = Vec::new();
    for (oi, o) in input.others.iter().enumerate() {
        for file in &o.files {
            let Some(lang) = lang_for(file) else { continue };
            // Its text is not here: the names its host reported its changed lines call.
            if let Some(sy) = match &o.to {
                To::Workspace(w) => reported_symbols(w, file),
                To::Commit(_) => None,
            } {
                let lines = match &o.to {
                    To::Workspace(w) => crate::workspaces::content(w).map(|x| x.hunks_since(&o.from, file)).unwrap_or_default(),
                    To::Commit(_) => vec![],
                };
                let span = lines.iter().filter(|h| h.new.1 >= h.new.0).fold(None, |acc: Option<Range>, h| Some(acc.map_or(h.new, |a| (a.0.min(h.new.0), a.1.max(h.new.1)))));
                for (name, c) in &names {
                    let sym = format!("{} (signature)", c.qualname);
                    if !sy.uses.iter().any(|u| u == name) || out.iter().zip(&from_other).any(|(f, &i)| f.path.as_deref() == Some(c.file.as_str()) && f.symbols.as_ref().and_then(|s| s.first()) == Some(&sym) && i == oi) {
                        continue;
                    }
                    let what = if c.change == SignatureChangeKind::Removed { format!("you removed or renamed {}", c.qualname) } else { format!("you changed {}'s signature", c.qualname) };
                    let message = format!(
                        "{}: {what}, but {} added code calling {name} in {file}{} (as its host reports it: its code is not on this machine) — check those uses (write skew)",
                        c.file,
                        o.who,
                        span.map(|r| format!(" {}", fmt(Some(r)))).unwrap_or_default()
                    );
                    let mut f = Finding::new("write_skew", Severity::Medium, input.txn.id, &message);
                    f.direction = Some("incoming".into());
                    f.path = Some(c.file.clone());
                    f.lines = Some(c.old_range);
                    f.other_lines = span;
                    f.precision = "names".into();
                    f.live = o.live;
                    f.other = o.other.clone();
                    f.call_ids = (input.call_ids_for)(&c.file);
                    f.symbols = Some(vec![sym]);
                    out.push(f);
                    from_other.push(oi);
                }
                continue;
            }
            let Some(after) = o.to.read(input.repo_cwd, file) else { continue };
            let before = show_at(input.repo_cwd, &o.from, file);
            // New-side ranges of the other side's changes to this file (whole file if it was created).
            let hunks: Vec<Range> = match &before {
                None => vec![(1, (after.split('\n').count() as i64).max(1))],
                Some(_) => {
                    let hunks = match &o.to {
                        To::Commit(c) => parse_hunks(git_maybe(input.repo_cwd, &["diff", "--no-renames", "-U0", &o.from, c, "--", file]).as_deref().unwrap_or("")),
                        To::Workspace(w) => crate::workspaces::content(w).map(|x| x.hunks_since(&o.from, file)).unwrap_or_default(),
                    };
                    hunks.into_iter().map(|h| h.new).collect()
                }
            };
            // A symbol's own definition header isn't a *use* of it.
            let own_headers: Vec<(String, [usize; 2])> =
                extract_symbols(&after, lang).into_iter().filter(|s| names.contains_key(s.name.as_str())).map(|s| (s.name, s.signature)).collect();
            for &h in &hunks {
                if h.1 < h.0 {
                    continue;
                }
                for (name, c) in &names {
                    let header = own_headers.iter().find(|d| d.0 == *name);
                    let mut ranges: Vec<[usize; 2]> = Vec::new();
                    match header {
                        Some((_, sig)) if (sig[0] as i64) <= h.1 && h.0 <= sig[1] as i64 => {
                            if h.0 < sig[0] as i64 {
                                ranges.push([h.0 as usize, sig[0] - 1]);
                            }
                            if h.1 > sig[1] as i64 {
                                ranges.push([sig[1] + 1, h.1 as usize]);
                            }
                        }
                        _ => ranges.push(lang_range(h)),
                    }
                    if ranges.is_empty() {
                        continue;
                    }
                    let mut refs = NameRefs::new(Some(o.to.reader(input.repo_cwd)));
                    refs.add(file, &after, Lines::Ranges(&ranges), AddOpts::default());
                    let def_text = show_at(input.repo_cwd, input.base, &c.file);
                    if refs.resolves(&c.file, &c.qualname, &[def_text.as_deref()]) != Resolution::Yes {
                        continue;
                    }
                    let sym = format!("{} (signature)", c.qualname);
                    if out.iter().zip(&from_other).any(|(f, &i)| f.path.as_deref() == Some(c.file.as_str()) && f.symbols.as_ref().and_then(|s| s.first()) == Some(&sym) && i == oi) {
                        continue;
                    }
                    let what = if c.change == SignatureChangeKind::Removed {
                        format!("you removed or renamed {}", c.qualname)
                    } else if c.reported {
                        format!("you changed {}'s signature (`{}` before; as your host reports it: the new code is not on this machine)", c.qualname, c.before)
                    } else {
                        format!("you changed {}'s signature (`{}` → `{}`)", c.qualname, c.before, c.after.as_deref().unwrap_or("null"))
                    };
                    let message = format!(
                        "{}: {what}, but {} added code using {name} in {file} {} that your snapshot didn't have — update those uses too (write skew)",
                        c.file,
                        o.who,
                        fmt(Some(h))
                    );
                    let mut f = Finding::new("write_skew", Severity::High, input.txn.id, &message);
                    f.direction = Some("incoming".into());
                    f.path = Some(c.file.clone());
                    f.lines = Some(c.old_range);
                    f.other_lines = Some(h);
                    // The change is from the list its host reported (its text is not here).
                    f.precision = if c.reported { "names" } else { "symbol" }.into();
                    f.live = o.live;
                    f.other = o.other.clone();
                    f.call_ids = (input.call_ids_for)(&c.file);
                    f.symbols = Some(vec![sym]);
                    out.push(f);
                    from_other.push(oi);
                }
            }
        }
    }
    out
}

/// Annotate line-level findings with the symbols and facets they touch (base-version coordinates), and upgrade
/// disjoint-line `ww` findings that land in the same function to medium.
pub fn annotate_with_symbols(findings: &mut [Finding], repo_cwd: &str, base: &str) {
    if !symbols_ready() {
        return;
    }
    let mut cache: HashMap<String, Vec<CodeSymbol>> = HashMap::new();
    for f in findings.iter_mut() {
        let Some(path) = f.path.clone() else { continue };
        if (f.kind != "ww" && f.kind != "stale_read") || f.precision != "lines" {
            continue;
        }
        let syms = cache.entry(path.clone()).or_insert_with(|| {
            let lang = lang_for(&path);
            let src = lang.and_then(|_| show_at(repo_cwd, base, &path));
            match (lang, src) {
                (Some(l), Some(s)) => extract_symbols(&s, l),
                _ => Vec::new(),
            }
        });
        if syms.is_empty() {
            continue;
        }
        let mine = f.lines.map(|r| symbols_touching(syms, lang_range(r))).unwrap_or_default();
        let theirs = f.other_lines.map(|r| symbols_touching(syms, lang_range(r))).unwrap_or_default();
        let shared: Vec<_> = mine.iter().filter(|m| theirs.iter().any(|t| t.symbol.qualname == m.symbol.qualname)).collect();
        let mut names: IndexSet<String> = IndexSet::new();
        for t in mine.iter().chain(theirs.iter()) {
            names.insert(describe_touch(t));
        }
        let names: Vec<String> = names.into_iter().collect();
        if !names.is_empty() {
            f.symbols = Some(names.clone());
        }
        if f.kind == "ww" && f.severity == Severity::Low && !shared.is_empty() {
            f.severity = Severity::Medium;
            let base_msg = f.message.strip_suffix(" — likely auto-mergeable, review the combination").unwrap_or(&f.message).to_string();
            let inside: Vec<&str> = shared.iter().map(|s| s.symbol.qualname.as_str()).collect();
            f.message = format!("{base_msg} — both inside {}: review the combined function", inside.join(", "));
        } else if !names.is_empty() {
            let shown = if !theirs.is_empty() { theirs.iter().map(describe_touch).collect::<Vec<_>>().join(", ") } else { names.join(", ") };
            f.message = format!("{} [{shown}]", f.message);
        }
    }
}

pub fn commits_label(commits: Option<&[String]>) -> String {
    match commits {
        Some(c) if !c.is_empty() => c.iter().map(|x| short(x)).collect::<Vec<_>>().join(", "),
        _ => String::new(),
    }
}

// ---------------------------------------------------------------- symbol-aware stale reads

/// What T's own changes depend on: the names its changed lines use (resolved with NameRefs: ask `refs.resolves(file,
/// qualname)`, never by name alone), and the symbols it modified (`file:qualname`).
pub struct OwnFootprint {
    pub refs: NameRefs,
    pub modified: IndexSet<String>,
}

/// Names referenced on T's changed lines (new side) across its write set, and the symbols those changes touch.
pub fn own_footprint(repo_cwd: &str, base: &str, workspace: &Workspace, write_set: &[String]) -> OwnFootprint {
    footprint_of(repo_cwd, base, &To::Workspace(workspace.clone()), write_set)
}

/// The same footprint for any change: from a commit to a commit or to a workspace's current state.
pub fn footprint_of(repo_cwd: &str, base: &str, to: &To, write_set: &[String]) -> OwnFootprint {
    let mut out = OwnFootprint { refs: NameRefs::new(Some(to.reader(repo_cwd))), modified: IndexSet::new() };
    for file in write_set {
        let lang = lang_for(file);
        let content = to.read(repo_cwd, file);
        let before = show_at(repo_cwd, base, file);
        let hunks = match to {
            To::Commit(c) => diff_hunks(repo_cwd, base, c, file),
            To::Workspace(w) => workspace_hunks(w, base, file),
        };
        let new_ranges: Vec<[usize; 2]> = match (&before, &content) {
            (None, Some(c)) => vec![[1, c.split('\n').count().max(1)]],
            _ => hunks.iter().filter(|h| h.new.1 >= h.new.0).map(|h| lang_range(h.new)).collect(),
        };
        // Without a parser, every identifier-like token on the changed lines is a 'maybe' use.
        if let Some(c) = &content {
            if !new_ranges.is_empty() {
                out.refs.add(file, c, Lines::Ranges(&new_ranges), AddOpts::default());
            }
        }
        let Some(lang) = lang.filter(|_| symbols_ready()) else { continue };
        if let Some(b) = &before {
            let syms = extract_symbols(b, lang);
            for h in &hunks {
                if h.old.1 >= h.old.0 {
                    for t in symbols_touching(&syms, lang_range(h.old)) {
                        out.modified.insert(format!("{file}:{}", t.symbol.qualname));
                    }
                }
            }
        }
        if let Some(c) = &content {
            let syms = extract_symbols(c, lang);
            for r in &new_ranges {
                for t in symbols_touching(&syms, *r) {
                    out.modified.insert(format!("{file}:{}", t.symbol.qualname));
                }
            }
        }
    }
    out
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChangedSymbol {
    pub qualname: String,
    pub name: String,
    /// `foo (body)`, `Cart.total (signature+body)`, or `g1 (new)` for a definition the snapshot didn't have.
    pub label: String,
    /// The definition's lines in the base version; None for a new symbol.
    pub base_range: Option<Range>,
}

/// The symbols one hunk changes: base-version symbols on its old side, target-version symbols on its new side. None
/// when some non-blank changed line lies outside every definition, so the hunk can't be attributed to symbols.
pub fn hunk_symbols(hunk: &Hunk, before: &str, after: &str, lang: Lang) -> Option<Vec<ChangedSymbol>> {
    if !can_parse_source(before, lang) || !can_parse_source(after, lang) {
        return None;
    }
    let base_syms = extract_symbols(before, lang);
    let target_syms = extract_symbols(after, lang);
    if !symbols_ready() {
        return None;
    }
    let base_names: HashSet<&str> = base_syms.iter().map(|s| s.qualname.as_str()).collect();
    let mut found: IndexMap<String, (ChangedSymbol, HashSet<&'static str>)> = IndexMap::new();
    let mut side = |r: Range, src: &str, syms: &[CodeSymbol], is_new: bool| -> bool {
        let lines: Vec<&str> = src.split('\n').collect();
        let mut l = r.0;
        while l <= r.1 {
            let t = if l >= 1 { lines.get((l - 1) as usize).copied().unwrap_or("") } else { "" };
            if !mascc_stig_lang::js::trim(t).is_empty() {
                let lu = l.max(0) as usize;
                let hits = symbols_touching(syms, [lu, lu]);
                if hits.is_empty() {
                    return false;
                }
                for t in hits {
                    let q = t.symbol.qualname.clone();
                    let fresh = is_new && !base_names.contains(q.as_str());
                    let entry = found.entry(q.clone()).or_insert_with(|| {
                        let b = base_syms.iter().find(|s| s.qualname == q);
                        (ChangedSymbol { qualname: q.clone(), name: t.symbol.name.clone(), label: String::new(), base_range: b.map(|b| core_range(b.range)) }, HashSet::new())
                    });
                    if fresh {
                        entry.1.insert("new");
                    } else {
                        for x in &t.facets {
                            entry.1.insert(if *x == Facet::Signature { "signature" } else { "body" });
                        }
                    }
                }
            }
            l += 1;
        }
        true
    };
    if !side(hunk.old, before, &base_syms, false) || !side(hunk.new, after, &target_syms, true) {
        return None;
    }
    Some(
        found
            .into_values()
            .map(|(sym, facets)| {
                let label = if facets.contains("new") {
                    "new".to_string()
                } else {
                    ["signature", "body"].into_iter().filter(|x| facets.contains(x)).collect::<Vec<_>>().join("+")
                };
                ChangedSymbol { label: format!("{} ({label})", sym.qualname), ..sym }
            })
            .collect(),
    )
}
