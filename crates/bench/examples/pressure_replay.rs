//! Replays the notifications recorded in stig's stores through a pressure score, to calibrate the warning tiers
//! before building them: a helper for that calibration, not part of the bench. The model is mascc_bench::pressure.
//!
//! Always on a copy of a store (`sqlite3 <state.db> ".backup <copy>"`): the copy is opened read-only.
//!
//! `pressure_replay features <name> <copy.db> [<repo>]`: one JSON line per notification with its features. `<repo>` is
//! the repository's main checkout: it tells the main-checkout sessions, and `git check-ignore` there (read-only)
//! tells the paths git ignores.
//! `pressure_replay sweep <labels.jsonl> <name>=<copy.db>[@<repo>]...`: markdown tables, per store, of what the
//! threshold design would have done with the labelled notifications, over thresholds, size discounts, decays, weights,
//! and with each exception and each never rule switched off. `labels.jsonl`: `{id: "<name>:<notification id>",
//! label: useful|info|noise|unclear}` per line (unclear and missing ids count as unlabelled).
//! `pressure_replay traces <trace.json>...`: each warning of the golden traces and what the recommended defaults do
//! with it.
//! `pressure_replay tiers <name>=<copy.db>[@<repo>]...`: what stig's tiers as built (mascc_stig_live::tiers, the default
//! policy) do with every recorded notification: per kind, how many interrupt, wait for the digest, are recorded only, or
//! are moot when they would be delivered; and the interruptions per active session-hour, today's and under the tiers
//! (with the ceiling, `signals.budget`), with and without the findings today's names rule no longer makes.
//! `pressure_replay explain <labels.jsonl> <name>=<copy.db>[@<repo>]`: each labelled notification's features and its
//! outcome under the recommended defaults, as tab-separated lines (kind, label, outcome, never rules, exception, dep).

use std::collections::{HashMap, HashSet};
use std::path::Path;

use mascc_bench::pressure::{replay, trace_features, Feat, Never, Outcome, Params, Store, Weights, NEVERS};
use mascc_stig_core::policy::{default_policy, DEFAULT_BUDGET};
use mascc_stig_lang::names::{file_kind, hunks, plain, refers, sees, significant, FileKind, Name, Scope};
use serde_json::Value;

/// Whether today's names rule still gives each reason of a recorded names finding: the `rejudge` of
/// examples/names_replay.rs, on the finding's shown hunks. A line reason (`read`, `wrote`) is always kept; a name
/// reason when a name of the hunks that today's rule keeps is that word; a word in no shown line (a hunk was cut) is
/// kept, to be safe.
fn judge(path: &str, d: &Value) -> Option<Vec<bool>> {
    let none = |_: &str| false;
    let (mut before, mut after) = (String::new(), String::new());
    for h in d["hunks"].as_array().into_iter().flatten() {
        for l in h["lines"].as_array().into_iter().flatten().filter_map(Value::as_str) {
            match l.split_at(l.len().min(1)) {
                ("-", t) => before.push_str(&format!("{t}\n")),
                ("+", t) => after.push_str(&format!("{t}\n")),
                (_, t) if t.starts_with(" … ") || t.starts_with("… ") => {}
                (_, t) => {
                    before.push_str(&format!("{t}\n"));
                    after.push_str(&format!("{t}\n"));
                }
            }
        }
        before.push_str("\n\n\n\n\n\n\n\n");
        after.push_str("\n\n\n\n\n\n\n\n");
    }
    let hs = hunks(path, &before, &after);
    let names: Vec<Name> = hs.iter().flat_map(|h| h.names(&none).into_iter().cloned()).collect();
    let all: Vec<Name> = hs.iter().flat_map(|h| h.gone.iter().chain(h.came.iter()).chain(h.kept.iter()).cloned()).collect();
    let mut out = Vec::new();
    for w in d["why"].as_array().into_iter().flatten() {
        let Some(word) = w["word"].as_str() else {
            out.push(true);
            continue;
        };
        let r = Name { text: word.to_string(), def: false, weak: false, alt: None, key_def: false, local: false, scope: Scope::Any, implements: None };
        let at = w["path"].as_str().unwrap_or("");
        let prose = matches!(file_kind(at), FileKind::Markdown | FileKind::Text);
        let code = file_kind(path) == FileKind::Code;
        let tests = path.ends_with(".rs") && (path.starts_with("tests/") || path.contains("/tests/"));
        let kept = names.iter().any(|n| (n.scope != Scope::File || sees(path, at)) && !(prose && code && plain(n)) && (n.key() == r.key() || refers(&r, n)));
        let dropped = !kept
            && (all.iter().any(|n| n.key() == r.key())
                || !significant(&r)
                || prose && code && plain(&r)
                || !code && plain(&r)
                || tests && !sees(path, at));
        out.push(!dropped);
    }
    Some(out)
}

/// The defaults this calibration recommends.
fn recommended() -> Params {
    Params { threshold: 1.0, w: Weights { wrote: 1.0, ..Weights::default() }, alpha: 0.0, half_life_ms: None, exceptions: [true; 4], nevers: [true; 6], near_names: true, carry_min: 0.0 }
}

struct Loaded {
    name: String,
    feats: Vec<Feat>,
    hours: f64,
    today: usize,
}

fn load(spec: &str) -> Loaded {
    let (name, rest) = spec.split_once('=').expect("<name>=<copy.db>[@<repo>]");
    let (db, repo) = match rest.split_once('@') {
        Some((d, r)) => (d, Some(r)),
        None => (rest, None),
    };
    let store = Store::load(name, Path::new(db)).expect("store");
    let ign = repo.map(|r| mascc_stig_git::ignore::ignored_among(r, &store.candidate_paths())).unwrap_or_default();
    let feats = store.features(&ign, repo, &judge);
    Loaded { name: name.to_string(), hours: store.active_hours(15 * 60_000), today: store.shown_messages(), feats }
}

fn labels(path: &str) -> HashMap<String, String> {
    std::fs::read_to_string(path)
        .expect("labels")
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter_map(|v| Some((v["id"].as_str()?.to_string(), v["label"].as_str()?.to_string())))
        .filter(|(_, l)| l != "unclear")
        .collect()
}

/// One row: per label, how many interrupted (at once + late), waited for the digest, were recorded only.
fn row(l: &Loaded, lab: &HashMap<String, String>, p: &Params, what: &str) -> String {
    let r = replay(&l.feats, p);
    let mut c: HashMap<(&str, Outcome), usize> = HashMap::new();
    let (mut exc, mut exc_kept) = (0, 0);
    for f in &l.feats {
        let o = r.outcome[&f.key];
        let label = lab.get(&f.key).map_or("none", String::as_str);
        *c.entry((label, o)).or_default() += 1;
        if f.exception.is_some() && !f.never.iter().any(|n| p.nevers[NEVERS.iter().position(|x| x == n).unwrap()]) {
            exc += 1;
            exc_kept += (o == Outcome::Interrupt) as usize;
        }
    }
    let g = |label: &str, o: Outcome| c.get(&(label, o)).copied().unwrap_or(0);
    let cell = |label: &str| format!("{}+{} / {} / {}", g(label, Outcome::Interrupt), g(label, Outcome::Late), g(label, Outcome::Digest), g(label, Outcome::Record));
    let msgs: usize = r.messages.values().sum();
    format!("| {what} | {} | {} | {} | {} | {exc_kept}/{exc} | {msgs} | {:.2} |", cell("useful"), cell("info"), cell("noise"), cell("none"), msgs as f64 / l.hours.max(1e-9))
}

const HEAD: &str = "| parameters | useful: now+late / digest / record | info | noise | unlabelled | exceptions interrupting | messages | per session-hour |\n|---|---|---|---|---|---|---|---|";

fn today(l: &Loaded, lab: &HashMap<String, String>) -> String {
    let mut c: HashMap<(&str, bool), usize> = HashMap::new();
    for f in &l.feats {
        *c.entry((lab.get(&f.key).map_or("none", String::as_str), f.shown)).or_default() += 1;
    }
    let cell = |x: &str| format!("{} shown / {} not", c.get(&(x, true)).copied().unwrap_or(0), c.get(&(x, false)).copied().unwrap_or(0));
    format!(
        "| today (every finding a message) | {} | {} | {} | {} | | {} | {:.2} |",
        cell("useful"),
        cell("info"),
        cell("noise"),
        cell("none"),
        l.today,
        l.today as f64 / l.hours.max(1e-9)
    )
}

fn sweep(lab: &HashMap<String, String>, stores: &[Loaded]) {
    let base = recommended();
    for l in stores {
        let n = l.feats.len();
        let labelled = l.feats.iter().filter(|f| lab.contains_key(&f.key)).count();
        println!("\n### {} ({} notifications, {} labelled, {:.1} active session-hours)\n", l.name, n, labelled, l.hours);
        println!("#### Thresholds (weights, decay and rules at the recommended defaults)\n\n{HEAD}\n{}", today(l, lab));
        for t in [0.15, 0.3, 0.5, 0.75, 1.0, 1.5, 2.0, 3.0, 5.0] {
            println!("{}", row(l, lab, &Params { threshold: t, ..base.clone() }, &format!("threshold {t}")));
        }
        println!("\n#### Threshold × weight of written lines × size discount\n\n{HEAD}");
        for t in [0.5, 1.0, 1.5, 2.0, 3.0] {
            for wrote in [0.6, 1.0] {
                for alpha in [0.0, 0.5] {
                    let p = Params { threshold: t, alpha, w: Weights { wrote, ..base.w.clone() }, ..base.clone() };
                    println!("{}", row(l, lab, &p, &format!("threshold {t}, wrote {wrote}, alpha {alpha}")));
                }
            }
        }
        println!("\n#### What a crossing's message carries\n\n{HEAD}");
        for m in [0.0, 0.2, 0.5, 1.0] {
            println!("{}", row(l, lab, &Params { carry_min: m, ..base.clone() }, &format!("pending signals of {m} and more")));
        }
        println!("\n#### Size discount (alpha) and read decay (half-life), threshold 1\n\n{HEAD}");
        for alpha in [0.0, 0.5, 1.0] {
            for (h, hn) in [(None, "none"), (Some(10.0), "10 min"), (Some(30.0), "30 min"), (Some(120.0), "2 h")] {
                let p = Params { alpha, half_life_ms: h.map(|m| m * 60_000.0), ..base.clone() };
                println!("{}", row(l, lab, &p, &format!("alpha {alpha}, half-life {hn}")));
            }
        }
        println!("\n#### Weights, threshold 1\n\n{HEAD}");
        let w = base.w.clone();
        let variants: Vec<(&str, Weights)> = vec![
            ("recommended (sym 1, wrote 1, sym-read 0.25, read 0.15, drift 0.2, breaks 1, conflict 0.5)", w.clone()),
            ("wrote 0.6", Weights { wrote: 0.6, ..w.clone() }),
            ("wrote 0.4", Weights { wrote: 0.4, ..w.clone() }),
            ("read 0.3, sym-read 0.5", Weights { read: 0.3, sym_read: 0.5, ..w.clone() }),
            ("read 0.05, sym-read 0.1", Weights { read: 0.05, sym_read: 0.1, ..w.clone() }),
            ("drift 0.5", Weights { drift: 0.5, ..w.clone() }),
            ("conflict 0 (no fits units)", Weights { conflict: 0.0, ..w.clone() }),
            ("drift per commit behind 0.1", Weights { drift_commit: 0.1, ..w.clone() }),
            ("file-level reads x1 (no discount)", Weights { file_only: 1.0, ..w.clone() }),
            ("file-level reads x0.25", Weights { file_only: 0.25, ..w.clone() }),
            ("breaks 0.6 (outgoing breaks below the threshold)", Weights { breaks: 0.6, ..w.clone() }),
        ];
        for (name, w) in variants {
            println!("{}", row(l, lab, &Params { w, ..base.clone() }, name));
        }
        println!("\n#### Each exception and each never rule off (the rest at the defaults)\n\n{HEAD}");
        println!("{}", row(l, lab, &base, "all on"));
        for e in 0..4 {
            let mut p = base.clone();
            p.exceptions[e] = false;
            println!("{}", row(l, lab, &p, &format!("exception {} off", e + 1)));
        }
        for (i, nv) in NEVERS.iter().enumerate() {
            let mut p = base.clone();
            p.nevers[i] = false;
            println!("{}", row(l, lab, &p, &format!("never `{}` off", never_name(*nv))));
        }
        let none = Params { exceptions: [false; 4], nevers: [false; 6], ..base.clone() };
        println!("{}", row(l, lab, &Params { near_names: false, ..base.clone() }, "names across packages weigh as calls"));
        println!("{}", row(l, lab, &none, "no exception, no never rule"));
    }
}

fn never_name(n: Never) -> String {
    serde_json::to_value(n).unwrap().as_str().unwrap().to_string()
}

/// What the tiers as built do with one store's notifications (see the module's doc).
fn tiers(spec: &str) {
    let (name, rest) = spec.split_once('=').expect("<name>=<copy.db>[@<repo>]");
    let (db, repo) = match rest.split_once('@') {
        Some((d, r)) => (d, Some(r)),
        None => (rest, None),
    };
    let store = Store::load(name, Path::new(db)).expect("store");
    let ign = repo.map(|r| mascc_stig_git::ignore::ignored_among(r, &store.candidate_paths())).unwrap_or_default();
    let feats = store.features(&ign, repo, &judge);
    let dropped: HashSet<String> = feats.iter().filter(|f| f.never.contains(&Never::NamesDropped)).map(|f| f.key.clone()).collect();
    let hours = store.active_hours(15 * 60_000);
    let policy = default_policy();
    // Per kind: (interrupt, digest, record, moot); and the interrupting deliveries: (session, call time) → exception?
    let mut by_kind: std::collections::BTreeMap<String, [usize; 4]> = std::collections::BTreeMap::new();
    let mut by_class: std::collections::BTreeMap<&'static str, usize> = std::collections::BTreeMap::new();
    let mut deliveries: [HashMap<(String, i64), bool>; 2] = [HashMap::new(), HashMap::new()];
    let mut told: HashSet<String> = HashSet::new();
    // Interrupting notifications (not deliveries: the calibration counted each crossing as a message).
    let mut notes_interrupting = [0usize; 2];
    for n in &store.notes {
        let key = format!("{name}:{}", n.id);
        let row = Store::row(n);
        let session = n.session.split('/').next().unwrap_or(&n.session).to_string();
        let (next, brk) = store.next_call_and_break(&n.session, n.created);
        let shared = n.kind == "isolation_violation" && n.detail["violation"] == "shared_workspace";
        let at_next = store.tier_facts(n, next.unwrap_or(i64::MAX), shared && told.contains(&session));
        let class = mascc_stig_live::tiers::class_of(&row, &at_next);
        let level = policy.signals.resolve(&n.kind, class);
        // Moot when it would be delivered: at the next call for what interrupts, at the next break for the digest.
        let at = if level == "interrupt" { next } else { brk };
        // Superseded in the store (a repeat, or advice a later sync answered): today's runtime supersedes it too.
        let moot = match at {
            _ if n.detail.get("superseded").is_some() => Some("superseded"),
            Some(t) => mascc_stig_live::tiers::moot_of(&row, class, &store.tier_facts(n, t, shared && told.contains(&session))),
            None => Some("no_next_call"),
        };
        let level = if moot.is_some() { policy.signals.resolve(&n.kind, "moot") } else { level };
        let slot = match (moot.is_some(), level) {
            (true, "silent") => 3,
            (_, "interrupt") => 0,
            (_, "digest") => 1,
            _ => 2,
        };
        by_kind.entry(n.kind.clone()).or_default()[slot] += 1;
        *by_class.entry(if moot.is_some() { "moot" } else { class }).or_default() += 1;
        if shared && slot < 2 {
            told.insert(session.clone());
        }
        if slot == 0 {
            notes_interrupting[0] += 1;
            notes_interrupting[1] += (!dropped.contains(&key)) as usize;
        }
        if let (0, Some(t)) = (slot, next) {
            for (i, d) in deliveries.iter_mut().enumerate() {
                if i == 1 && dropped.contains(&key) {
                    continue;
                }
                let e = d.entry((session.clone(), t)).or_insert(false);
                *e |= mascc_stig_live::tiers::is_exception(class);
            }
        }
    }
    // The ceiling: per session, an interrupting delivery past `signals.budget` in the hour before it waits for the
    // digest, unless it carries an exception.
    let ceiling = |d: &HashMap<(String, i64), bool>| -> (usize, usize) {
        let mut per: HashMap<&str, Vec<(i64, bool)>> = HashMap::new();
        for ((s, t), e) in d {
            per.entry(s.as_str()).or_default().push((*t, *e));
        }
        let (mut kept, mut held) = (0, 0);
        for v in per.values_mut() {
            v.sort();
            let mut done: Vec<i64> = Vec::new();
            for &(t, e) in v.iter() {
                let recent = done.iter().filter(|&&x| x > t - 3_600_000).count() as i64;
                if recent >= DEFAULT_BUDGET && !e {
                    held += 1;
                } else {
                    done.push(t);
                    kept += 1;
                }
            }
        }
        (kept, held)
    };
    // Duplicate work as stig now finds it (mascc_stig_live::dup, replayed in time order by mascc_bench::dup::built): each
    // finding is told to every session of both works; the same names in the same file interrupt at the session's next
    // call, the rest wait for the digest.
    let mut dup_rows: Vec<(String, usize, usize, usize, usize)> = Vec::new();
    let mut dup_line = String::new();
    if let Some(r) = repo {
        let ds = mascc_bench::dup::Store::load(name, Path::new(db)).expect("store");
        let found = mascc_bench::dup::built(&ds, Some(Path::new(r)));
        for (label, base) in [("every recorded finding", 0), ("without findings today's names rule drops", 1)] {
            let mut d = deliveries[base].clone();
            let (mut interrupting, mut digest) = (0, 0);
            for f in &found {
                for s in f.works.iter().flat_map(|&w| ds.works[w].sessions.iter()) {
                    if !f.interrupt {
                        digest += 1;
                        continue;
                    }
                    interrupting += 1;
                    if let (Some(t), _) = store.next_call_and_break(s, f.at) {
                        d.entry((s.clone(), t)).or_insert(false);
                    }
                }
            }
            let (kept, held) = ceiling(&d);
            dup_rows.push((label.to_string(), kept, held, interrupting, digest));
        }
        dup_line = format!("Duplicates (built): {} findings, {} of them the same names in the same file.\n\n", found.len(), found.iter().filter(|f| f.interrupt).count());
    }
    let today = store.shown_messages();
    let (all, all_held) = ceiling(&deliveries[0]);
    let (now, now_held) = ceiling(&deliveries[1]);
    println!("## {name}: {} notifications, {hours:.1} active session-hours\n\n{dup_line}", store.notes.len());
    let h = hours.max(1e-9);
    println!("| | interrupting deliveries | per session-hour | held by the ceiling | interrupting notifications | per session-hour |\n|---|---|---|---|---|---|");
    println!("| today (recorded) | {today} | {:.2} | | | |", today as f64 / h);
    println!("| tiers, every recorded finding | {all} | {:.2} | {all_held} | {} | {:.2} |", all as f64 / h, notes_interrupting[0], notes_interrupting[0] as f64 / h);
    println!("| tiers, without findings today's names rule drops ({}) | {now} | {:.2} | {now_held} | {} | {:.2} |", dropped.len(), now as f64 / h, notes_interrupting[1], notes_interrupting[1] as f64 / h);
    for (label, kept, held, interrupting, digest) in &dup_rows {
        let notes = notes_interrupting[if label.starts_with("every") { 0 } else { 1 }] + interrupting;
        println!("| tiers + duplicates ({interrupting} interrupting, {digest} digest notifications), {label} | {kept} | {:.2} | {held} | {notes} | {:.2} |", *kept as f64 / h, notes as f64 / h);
    }
    println!();
    println!("| kind | interrupt | digest | record | moot |\n|---|---|---|---|---|");
    for (k, c) in &by_kind {
        println!("| {k} | {} | {} | {} | {} |", c[0], c[1], c[2], c[3]);
    }
    println!("\n| class | notifications |\n|---|---|");
    for (c, n) in &by_class {
        println!("| {c} | {n} |");
    }
    println!();
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("features") => {
            let spec = match args.get(3) {
                Some(r) => format!("{}={}@{}", args[1], args[2], r),
                None => format!("{}={}", args[1], args[2]),
            };
            for f in load(&spec).feats {
                println!("{}", serde_json::to_string(&f).unwrap());
            }
        }
        Some("sweep") => {
            let lab = labels(&args[1]);
            let stores: Vec<Loaded> = args[2..].iter().map(|s| load(s)).collect();
            sweep(&lab, &stores);
        }
        Some("explain") => {
            let lab = labels(&args[1]);
            let l = load(&args[2]);
            let r = replay(&l.feats, &recommended());
            for f in &l.feats {
                let never: Vec<String> = f.never.iter().map(|n| never_name(*n)).collect();
                println!(
                    "{}\t{}\t{}\t{}\t{:?}\t{}\t{:?}\t{:?}>{:?}\t{}/{}\t{}",
                    f.key,
                    f.kind,
                    f.sub,
                    lab.get(&f.key).map_or("-", String::as_str),
                    r.outcome[&f.key],
                    never.join(","),
                    f.exception,
                    f.dep,
                    f.dep_today,
                    f.overlap_lines,
                    f.work_lines,
                    f.moot.as_deref().unwrap_or("")
                );
            }
        }
        Some("tiers") => {
            for spec in &args[1..] {
                tiers(spec);
            }
        }
        Some("traces") => {
            let p = recommended();
            for path in &args[1..] {
                let t: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
                let name = t["name"].as_str().unwrap_or("?").to_string();
                let fs = trace_features(&name, &t);
                let r = replay(&fs, &p);
                for f in &fs {
                    println!("{}\t{}\t{}\t{}\t{:?}\t{:?}\t{:?}", f.key, f.worker, f.kind, f.severity, f.dep, f.exception, r.outcome[&f.key]);
                }
            }
        }
        _ => eprintln!("usage: pressure_replay features <name> <copy.db> [<repo>] | sweep <labels.jsonl> <name>=<copy.db>[@<repo>]... | explain <labels.jsonl> <name>=<copy.db>[@<repo>] | traces <trace.json>... | tiers <name>=<copy.db>[@<repo>]..."),
    }
}
