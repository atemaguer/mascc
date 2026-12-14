//! The landing check's `write_skew` rule, outgoing direction (the second lander): the
//! work changes a function's signature, name or what it returns in a way its callers must follow, and the target (after
//! the merge) still has calls of it in the old form that the work didn't update.

use std::collections::{HashMap, HashSet};

use indexmap::IndexSet;
use mascc_stig_core::types::{Caller, Other};
use mascc_stig_core::{Finding, Severity, TxnRow};
use mascc_stig_git::git::{changed_files, git_maybe, merge_base};
use mascc_stig_lang::callers::{call_sites, callee_changes, change_words, site_list, CalleeChange, CallSite, Form};
use mascc_stig_lang::livesymbols::{contracts, symbol_diff, Contract};
use mascc_stig_lang::parse::{lang_for, symbols_ready, Lang};
use mascc_stig_store::rusqlite::params;

use crate::js::locale_compare;
use crate::si::txn_change;
use crate::symbolic::{read_workspace, show_at, To};
use crate::{Db, Result};

/// A changed definition and the calls of it, in the merged result's lines, that use the old form.
#[derive(Debug, Clone)]
pub struct BrokenCallers {
    pub change: CalleeChange,
    pub sites: Vec<CallSite>,
}

const PY_GLOBS: &[&str] = &["*.py", "*.pyi"];
const JS_GLOBS: &[&str] = &["*.ts", "*.tsx", "*.mts", "*.cts", "*.js", "*.jsx", "*.mjs", "*.cjs"];
const MAX_FILES: usize = 200;

fn line_set(t: Option<&str>) -> HashSet<String> {
    t.unwrap_or("").split('\n').map(|l| mascc_stig_lang::js::trim(l).to_string()).filter(|l| !l.is_empty()).collect()
}

/// Calls the work was told about (a warning, a finding, a refresh's text), and so had the chance to update: `path\ttext`.
pub fn warned_sites(db: &Db, txn_id: i64) -> Result<HashSet<String>> {
    let mut st = db.conn().prepare_cached(
        "SELECT detail_json AS d FROM notification WHERE recipient_txn = ? AND delivered_at IS NOT NULL
    AND kind IN ('write_skew', 'refresh') AND detail_json LIKE '%\"callers\"%'",
    )?;
    let rows: Vec<Option<String>> = st.query_map(params![txn_id], |r| r.get(0))?.collect::<std::result::Result<_, _>>()?;
    let mut out = HashSet::new();
    for d in rows.into_iter().flatten() {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(&d) else { continue };
        for c in v.get("callers").and_then(|c| c.as_array()).into_iter().flatten() {
            if let (Some(p), Some(t)) = (c.get("path").and_then(|x| x.as_str()), c.get("text").and_then(|x| x.as_str())) {
                out.insert(format!("{p}\t{t}"));
            }
        }
    }
    Ok(out)
}

/// A three-way merge of one file's text (`git merge-file`). None when they conflict (or git fails).
pub fn merge_text(base: Option<&str>, mine: Option<&str>, theirs: Option<&str>) -> Option<String> {
    let nl = |t: Option<&str>| t.map(|t| if t.ends_with('\n') { t.to_string() } else { format!("{t}\n") });
    let (base, mine, theirs) = (nl(base), nl(mine), nl(theirs));
    if theirs == base {
        return mine;
    }
    if mine == base || mine == theirs {
        return theirs;
    }
    let (base, mine, theirs) = (base?, mine?, theirs?);
    let dir = tempfile::Builder::new().prefix("mascc-merge-").tempdir().ok()?;
    let (m, b, t) = (dir.path().join("mine"), dir.path().join("base"), dir.path().join("theirs"));
    std::fs::write(&m, mine).ok()?;
    std::fs::write(&b, base).ok()?;
    std::fs::write(&t, theirs).ok()?;
    let out = std::process::Command::new("git").arg("merge-file").arg("-p").arg("--quiet").arg(&m).arg(&b).arg(&t).output().ok()?;
    if out.status.code() == Some(0) {
        Some(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        None
    }
}

/// What [`broken_callers`] found, and whether it looked at everything.
#[derive(Debug, Clone, Default)]
pub struct CallersCheck {
    pub broken: Vec<BrokenCallers>,
    /// Some: it ran out of its time budget (a branch that deletes or changes very many definitions): how much it did
    /// not look at. The rule's findings say so as a warning, never by blocking.
    pub unchecked: Option<String>,
}

impl std::ops::Deref for CallersCheck {
    type Target = Vec<BrokenCallers>;
    fn deref(&self) -> &Vec<BrokenCallers> {
        &self.broken
    }
}

/// The time [`broken_callers`] spends at most (`MASCC_BREAKS_BUDGET_MS`; default 60 s).
fn budget() -> std::time::Duration {
    let ms = std::env::var("MASCC_BREAKS_BUDGET_MS").ok().and_then(|v| v.parse::<u64>().ok()).unwrap_or(60_000);
    std::time::Duration::from_millis(ms)
}

/// Every word of the language family of `lang` among `names` that the files of `rev` spell, with the files: one
/// `git grep` for all of them (the rule asked git once per definition, which took 20 minutes for a branch that
/// deletes 900 files).
fn files_naming_all(cwd: &str, rev: &str, names: &IndexSet<String>, python: bool) -> HashMap<String, IndexSet<String>> {
    let mut out: HashMap<String, IndexSet<String>> = HashMap::new();
    if names.is_empty() {
        return out;
    }
    let Ok(dir) = tempfile::Builder::new().prefix("mascc-names-").tempdir() else { return out };
    let pats = dir.path().join("names");
    if std::fs::write(&pats, names.iter().cloned().collect::<Vec<_>>().join("\n") + "\n").is_err() {
        return out;
    }
    let pats_s = pats.to_string_lossy().into_owned();
    let mut args: Vec<&str> = vec!["grep", "-o", "-w", "-F", "-f", &pats_s, rev, "--"];
    args.extend(if python { PY_GLOBS } else { JS_GLOBS });
    let Some(text) = git_maybe(cwd, &args) else { return out };
    for l in text.split('\n') {
        // `<rev>:<path>:<word>`
        let Some(rest) = l.strip_prefix(rev).and_then(|r| r.strip_prefix(':')) else { continue };
        let Some((path, word)) = rest.rsplit_once(':') else { continue };
        let e = out.entry(word.to_string()).or_default();
        if e.len() < MAX_FILES {
            e.insert(path.to_string());
        }
    }
    out
}

/// The identifier-like words of a text.
fn words_of(t: &str) -> HashSet<&str> {
    t.split(|c: char| !(c.is_alphanumeric() || c == '_' || c == '$')).filter(|w| !w.is_empty()).collect()
}

/// The callers on the target that the work's changes break. `x`: the target tip. `merged`: the merge result (the
/// landing's candidate); without it, a file the work also changed is approximated. Bounded: definitions whose names
/// nothing outside the work's deletions spells cost nothing more, and past its time budget it stops and says so.
pub fn broken_callers(db: &Db, cwd: &str, txn: &TxnRow, x: &str, merged: Option<&str>) -> Result<CallersCheck> {
    let started = std::time::Instant::now();
    if !symbols_ready() {
        return Ok(CallersCheck::default());
    }
    let Some(net) = txn_change(db, cwd, txn, x)? else { return Ok(CallersCheck::default()) };
    if net.landed_in {
        return Ok(CallersCheck::default());
    }
    let from = net.from.as_str();
    let files: Vec<String> = match &net.to {
        To::Commit(c) => changed_files(cwd, from, c),
        To::Workspace(w) => crate::workspaces::content(w).map(|c| c.changed_since(from)).unwrap_or_default(),
    }
    .into_iter()
    .filter(|f| lang_for(f).is_some())
    .collect();
    if files.is_empty() {
        return Ok(CallersCheck::default());
    }
    let mine: IndexSet<&str> = files.iter().map(String::as_str).collect();
    let first_base = txn.base_commit.as_deref().and_then(|b| merge_base(cwd, x, b)).unwrap_or_else(|| from.to_string());
    let warned = warned_sites(db, txn.id)?;
    let memo: std::cell::RefCell<HashMap<String, Option<String>>> = Default::default();
    let at = |rev: &str, f: &str| -> Option<String> { memo.borrow_mut().entry(format!("{rev}\t{f}")).or_insert_with(|| show_at(cwd, rev, f)).clone() };
    let mine_at: std::cell::RefCell<HashMap<String, Option<String>>> = Default::default();
    let my_text = |f: &str| -> Option<String> {
        mine_at
            .borrow_mut()
            .entry(f.to_string())
            .or_insert_with(|| match &net.to {
                To::Commit(c) => show_at(cwd, c, f),
                To::Workspace(w) => read_workspace(w, f),
            })
            .clone()
    };
    // The work's own files that spell each word (its new text), for the files to look at and for moves.
    let mine_words: HashMap<String, Vec<String>> = {
        let mut m: HashMap<String, Vec<String>> = HashMap::new();
        for f in &files {
            if let Some(t) = my_text(f) {
                for w in words_of(&t) {
                    m.entry(w.to_string()).or_default().push(f.clone());
                }
            }
        }
        m
    };
    let contracts_memo: std::cell::RefCell<HashMap<String, Option<HashMap<String, Contract>>>> = Default::default();
    let moved_to = |name: &str, file: &str, before: &str, lang: Lang| -> Option<String> {
        let old: Contract = contracts_memo
            .borrow_mut()
            .entry(format!("{from}\t{file}"))
            .or_insert_with(|| contracts(before, lang).map(|m| m.into_iter().collect()))
            .as_ref()?
            .get(name)?
            .clone();
        for q in mine_words.get(name).into_iter().flatten() {
            if q == file || (lang_for(q) == Some(Lang::Python)) != (lang == Lang::Python) {
                continue;
            }
            let Some(now) = my_text(q) else { continue };
            let ql = lang_for(q)?;
            let def = contracts(&now, ql).and_then(|c| c.get(name).cloned());
            let was = at(from, q);
            let had = was.as_deref().and_then(|w| contracts(w, ql)).is_some_and(|c| c.contains_key(name));
            if def.is_some_and(|d| d.sig == old.sig) && !had {
                return Some(q.clone());
            }
        }
        None
    };
    // Files the work moved (git mv, maybe with edits): a moved file's definitions are judged by its new text, not as
    // all removed (else calls inside the moved file itself were reported as broken).
    let moves = {
        let (mut deleted, mut added) = (vec![], vec![]);
        for f in &files {
            match (at(from, f), my_text(f)) {
                (Some(b), None) => deleted.push((f.clone(), b)),
                (None, Some(a)) => added.push((f.clone(), a)),
                _ => {}
            }
        }
        crate::moves::moved_files(&deleted, &added)
    };
    let mut out = CallersCheck::default();
    let limit = budget();
    // First the changed definitions of every file, then one search of the tree for all their names.
    let mut per_file: Vec<(&String, Lang, String, Option<String>, Vec<CalleeChange>)> = vec![];
    for (i, f) in files.iter().enumerate() {
        if started.elapsed() > limit {
            out.unchecked = Some(format!("{} of {} changed files", files.len() - i, files.len()));
            break;
        }
        let lang = lang_for(f).unwrap();
        let Some(before) = at(from, f) else { continue }; // a new file: nothing on the target called it
        let after = my_text(f);
        let Some(diff) = symbol_diff(&before, after.as_deref().unwrap_or(""), lang) else { continue };
        let changes = callee_changes(f, &diff);
        if !changes.is_empty() {
            per_file.push((f, lang, before, after, changes));
        }
    }
    let tree = merged.unwrap_or(x);
    let names_of = |python: bool| -> IndexSet<String> {
        per_file.iter().filter(|p| p.1.is_python() == python).flat_map(|p| p.4.iter().map(|c| c.name.clone())).collect()
    };
    let naming_py = files_naming_all(cwd, tree, &names_of(true), true);
    let naming_js = files_naming_all(cwd, tree, &names_of(false), false);
    // Files the work deletes: on the target (without a merge) they still spell their own names; only a line the target
    // added to one since the work's base can be a call the deletion breaks.
    let x_changed: HashSet<String> = if merged.is_none() { changed_files(cwd, from, x).into_iter().collect() } else { HashSet::new() };
    let gone = |p: &str| mine.contains(p) && my_text(p).is_none();
    let total: usize = per_file.iter().map(|p| p.4.len()).sum();
    let mut done = 0usize;
    for (f, lang, before, after, changes) in per_file {
        let f: &String = f;
        if out.unchecked.is_some() {
            break;
        }
        let naming = if lang.is_python() { &naming_py } else { &naming_js };
        let x_text = at(x, f);
        let m_text = match merged {
            Some(m) => at(m, f),
            None => after.clone(),
        };
        let xc = x_text.as_deref().and_then(|t| contracts(t, lang));
        let mc = m_text.as_deref().and_then(|t| contracts(t, lang));
        for mut c in changes {
            if started.elapsed() > limit {
                out.unchecked = Some(format!("{} of {total} changed definitions", total - done));
                break;
            }
            done += 1;
            let Some(xs) = xc.as_ref().and_then(|m| m.get(&c.name)) else { continue };
            let ms = mc.as_ref().and_then(|m| m.get(&c.name));
            if ms.is_some_and(|ms| xs.sig == ms.sig && xs.returns == ms.returns) {
                continue;
            }
            // Where the name is spelled: the merged tree (or the target) and the work's own files. A deleted file counts
            // only for the lines the target added to it; a name nothing else spells breaks nothing.
            let mut paths: IndexSet<String> = naming
                .get(&c.name)
                .into_iter()
                .flatten()
                .filter(|p| !gone(p) || x_changed.contains(p.as_str()) || moves.contains_key(p.as_str()))
                .cloned()
                .collect();
            for p in mine_words.get(&c.name).into_iter().flatten() {
                paths.insert(p.clone());
            }
            paths.retain(|p| p != f || my_text(f).is_some() || x_changed.contains(f.as_str()) || moves.contains_key(f.as_str()));
            if paths.is_empty() {
                continue;
            }
            if c.removed && c.renamed_to.is_none() {
                c.moved_to = Some(moved_to(&c.name, f, &before, lang));
            }
            let defs = [Some(before.as_str()), after.as_deref()];
            let mut flagged: Vec<CallSite> = vec![];
            for p in &paths {
                // The old place of a file the work moved: what the target has there (its own new lines too) comes along
                // with the move, so its calls are judged in the moved file, where its own definitions are.
                if let Some(q) = moves.get(p.as_str()) {
                    let text = match merged {
                        Some(m) => at(m, q),
                        None => merge_text(at(from, p).as_deref(), my_text(q).as_deref(), at(x, p).as_deref()).or_else(|| my_text(q)),
                    };
                    let sites = text.map(|t| call_sites(q, &t, &c, &defs, None)).unwrap_or_default();
                    flagged.extend(sites.into_iter().filter(|s| s.form == Form::Old));
                    continue;
                }
                let base = line_set(at(from, p).as_deref());
                let mine_now = line_set(my_text(p).as_deref());
                let wrote: HashSet<&String> = mine_now.iter().filter(|l| !base.contains(*l)).collect();
                let merged3 = if merged.is_none() && mine.contains(p.as_str()) { merge_text(at(from, p).as_deref(), my_text(p).as_deref(), at(x, p).as_deref()) } else { None };
                let sites: Vec<CallSite> = if merged.is_some() || !mine.contains(p.as_str()) || merged3.is_some() {
                    let text = match merged {
                        Some(m) => at(m, p),
                        None => merged3.clone().or_else(|| at(x, p)),
                    };
                    text.map(|t| call_sites(p, &t, &c, &defs, None)).unwrap_or_default()
                } else {
                    let removed: HashSet<&String> = base.iter().filter(|l| !mine_now.contains(*l)).collect();
                    let from_x: Vec<CallSite> =
                        at(x, p).map(|t| call_sites(p, &t, &c, &defs, None)).unwrap_or_default().into_iter().filter(|s| !removed.contains(&s.text)).collect();
                    let own: Vec<CallSite> = my_text(p)
                        .map(|t| call_sites(p, &t, &c, &defs, None))
                        .unwrap_or_default()
                        .into_iter()
                        .filter(|s| wrote.contains(&s.text) && !from_x.iter().any(|x| x.text == s.text))
                        .collect();
                    from_x.into_iter().chain(own).collect()
                };
                let on_x = line_set(at(x, p).as_deref());
                let at_first = line_set(at(&first_base, p).as_deref());
                for s in sites {
                    if s.form == Form::Old {
                        flagged.push(s);
                    } else if s.form == Form::Returns && !wrote.contains(&s.text) {
                        let unseen = on_x.contains(&s.text) && !at_first.contains(&s.text);
                        if unseen || warned.contains(&format!("{p}\t{}", s.text)) {
                            flagged.push(s);
                        }
                    }
                }
            }
            if !flagged.is_empty() {
                flagged.sort_by(|a, b| locale_compare(&a.path, &b.path).then(a.line.cmp(&b.line)));
                out.broken.push(BrokenCallers { change: c, sites: flagged });
            }
        }
    }
    Ok(out)
}

fn facet_of(c: &CalleeChange) -> &'static str {
    if c.removed {
        "name"
    } else if c.params.is_some() {
        "signature"
    } else {
        "returns"
    }
}

/// The rule's findings: one per changed definition, with its broken calls (`callers`); and when the check ran out of
/// its time budget, one warning (low, precision `unchecked`) that says what it did not look at.
pub fn breaks_callers_findings(txn_id: i64, broken: &CallersCheck, target: &str, target_tip: &str, severity: Severity) -> Vec<Finding> {
    let unchecked = broken.unchecked.as_ref().map(|what| {
        let mut f = Finding::new(
            "write_skew",
            Severity::Low,
            txn_id,
            &format!(
                "not checked: too large: the calls on {target} of what your change removes or changes were not all checked ({what} not looked at, after {} s). Check that {target}'s callers still work",
                budget().as_secs()
            ),
        );
        f.direction = Some("outgoing".into());
        f.precision = "unchecked".into();
        f.other = Some(Other { commits: Some(vec![target_tip.to_string()]), ..Default::default() });
        f
    });
    broken
        .broken
        .iter()
        .map(|BrokenCallers { change: c, sites }| {
            let n = sites.len();
            let why = &sites[0].why;
            let list = site_list(&sites.iter().map(|s| (s.path.clone(), s.line)).collect::<Vec<_>>(), 3);
            let why_part = if why.is_empty() {
                String::new()
            } else if n == 1 {
                format!(" {why}")
            } else {
                format!(" (the first {why})")
            };
            let message = format!(
                "{}: {target} has {} of {} that your change breaks (you {}): {list}{why_part}. Update {} in your work, or keep {} compatible",
                c.file,
                if n == 1 { "a call".to_string() } else { format!("{n} calls") },
                c.name,
                change_words(c),
                if n == 1 { "that call" } else { "those calls" },
                c.name
            );
            let mut f = Finding::new("write_skew", severity, txn_id, &message);
            f.direction = Some("outgoing".into());
            f.path = Some(c.file.clone());
            f.precision = "symbol".into();
            f.other = Some(Other { commits: Some(vec![target_tip.to_string()]), ..Default::default() });
            f.symbols = Some(vec![format!("{} ({})", c.name, facet_of(c))]);
            f.def_path = Some(c.file.clone());
            f.callers = Some(sites.iter().map(|s| Caller { path: s.path.clone(), line: s.line as i64, text: s.text.clone() }).collect());
            f
        })
        .chain(unchecked)
        .collect()
}
