//! Counts how often parallel works duplicated each other in copies of stig's stores: the same new name, similar
//! changes, identical edits, and whether stig said anything and whether it mattered (mascc_bench::dup). A measurement
//! helper, not part of the bench.
//!
//! Always on a copy of a store (`sqlite3 <state.db> ".backup <copy>"`): the copy is opened read-only. `<repo>` is the
//! repository's main checkout, read with `git cat-file` and `git diff` only: it tells whether a name existed at a work's
//! base, and which duplicated lines survived into a work's landed commit.
//!
//! `dup_count [--commits] [--keep-base] [--k N] [--min N] [--floor F] [--jsonl <out>] [--quote <name>] <name>=<copy.db>[@<repo>]...` prints
//! markdown tables per store. `--jsonl` writes every finding as a JSON line (with the compared texts only for the
//! stores named by `--quote`, so others' code stays out of the file), for hand-checking. `--commits` compares the
//! landed works' own commits instead of the recorded writes (it covers writes recorded without text, not the works
//! that never landed, nor what a work wrote and later undid). `--keep-base`: the similarity detector also counts what
//! the work's base file already had (by default it is left out, when the repository has the base). `--at <rev>`
//! (with `<repo>`) adds a section: for each reported duplicate, whether both copies are still there at that commit
//! (mascc_bench::dup::still_in_both), to show that a cleanup removed them. `--built` (with `<repo>`) adds a section:
//! what the detectors stig runs (mascc_stig_live::dup, replayed by mascc_bench::dup::built) would have told, per pair of
//! works, and in which tier. `--fill` (with `<repo>`): a write recorded without text gets the lines its work's landing
//! added to that file (mascc_bench::dup::Store::fill_from_commits), as the runtime reads them from the file.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write as _;
use std::path::Path;

use mascc_bench::dup::{analyse, built, still_in_both, Finding, Git, Opts, Store};

fn pct(a: usize, b: usize) -> String {
    if b == 0 {
        "–".into()
    } else {
        format!("{a} ({:.0}%)", 100.0 * a as f64 / b as f64)
    }
}

/// One table row: how many findings, distinct work pairs, same file, told (any, ww, on the path, before the later
/// write), mattered, and its parts.
fn row(label: &str, fs: &[&Finding]) -> String {
    let n = fs.len();
    let pairs: BTreeSet<_> = fs.iter().map(|f| f.works.clone()).collect();
    let c = |p: &dyn Fn(&Finding) -> bool| fs.iter().filter(|f| p(f)).count();
    format!(
        "| {label} | {n} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} |",
        pairs.len(),
        pct(c(&|f| f.same_file), n),
        pct(c(&|f| f.ctx.told > 0), n),
        c(&|f| f.ctx.told_ww > 0),
        c(&|f| f.ctx.told_path > 0),
        c(&|f| f.ctx.told_before),
        pct(c(&|f| f.ctx.mattered()), n),
        c(&|f| f.ctx.aborted),
        c(&|f| f.ctx.survived.iter().flatten().any(|&s| s < 0.5)),
        c(&|f| f.ctx.conflict),
        c(&|f| f.ctx.after_land),
    )
}

const HEAD: &str = "| | findings | work pairs | same file | told | ww | on the path | before the later write | mattered | aborted | lines gone from a landing | conflict on the path | after the other landed |\n|---|---|---|---|---|---|---|---|---|---|---|---|---|";

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut o = Opts::default();
    let mut jsonl: Option<std::fs::File> = None;
    let mut quote: BTreeSet<String> = BTreeSet::new();
    let mut stores = Vec::new();
    let mut commits = false;
    let mut at: Option<String> = None;
    let mut as_built = false;
    let mut fill = false;
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        let mut next = || {
            i += 1;
            args.get(i).cloned().unwrap_or_else(|| panic!("{a} needs a value"))
        };
        match a.as_str() {
            "--k" => o.k = next().parse().unwrap(),
            "--min" => o.min_shingles = next().parse().unwrap(),
            "--floor" => o.floor = next().parse().unwrap(),
            "--jsonl" => jsonl = Some(std::fs::File::create(next()).unwrap()),
            "--commits" => commits = true,
            "--at" => at = Some(next()),
            "--built" => as_built = true,
            "--fill" => fill = true,
            "--keep-base" => o.subtract_base = false,
            "--quote" => {
                quote.insert(next());
            }
            s => {
                let (name, rest) = s.split_once('=').expect("<name>=<copy.db>[@<repo>]");
                let (db, repo) = rest.split_once('@').map_or((rest, None), |(d, r)| (d, Some(r.to_string())));
                stores.push((name.to_string(), db.to_string(), repo));
            }
        }
        i += 1;
    }
    for (name, db, repo) in stores {
        let mut s = Store::load(&name, Path::new(&db)).expect("open the copy");
        if fill {
            let n = s.fill_from_commits(Path::new(repo.as_deref().expect("--fill needs <repo>")));
            println!("({n} writes without text given their landing's lines for that file.)\n");
        }
        if commits {
            s.use_commits(Path::new(repo.as_deref().expect("--commits needs <repo>")));
        }
        let t0 = std::time::Instant::now();
        let (fs, cost) = analyse(&s, repo.as_deref().map(Path::new), &o);
        let took = t0.elapsed();
        let works_writing: BTreeSet<usize> = s.hunks.iter().map(|h| h.work).collect();
        println!("## {name}{}\n", if commits { " (from the landed commits)" } else { "" });
        println!(
            "{} works ({} writing), {} write hunks with text ({} skipped as made by a tool, {} lock files, {} without text, {} outside the repository); {} pairs of writing works open at the same time. Analysis {:.2}s.\n",
            s.works.len(),
            works_writing.len(),
            s.hunks.len(),
            s.skipped.0,
            s.skipped.1,
            s.skipped.2,
            s.skipped.3,
            cost.work_pairs,
            took.as_secs_f64()
        );
        let by = |d: &str| fs.iter().filter(|f| f.detector == d).collect::<Vec<_>>();

        println!("### Same new name\n\n{HEAD}");
        let sym = by("symbol");
        println!("{}", row("all", &sym));
        println!("{}", row("same language", &sym.iter().copied().filter(|f| f.same_lang).collect::<Vec<_>>()));
        println!("{}", row("same language, signatures match", &sym.iter().copied().filter(|f| f.same_lang && f.flag).collect::<Vec<_>>()));
        println!("{}", row("same language, other file, not a test", &sym.iter().copied().filter(|f| f.same_lang && !f.same_file && !f.paths.iter().any(|p| p.contains("test"))).collect::<Vec<_>>()));
        println!("{}", row("signatures match", &sym.iter().copied().filter(|f| f.flag).collect::<Vec<_>>()));
        println!("{}", row("same file", &sym.iter().copied().filter(|f| f.same_file).collect::<Vec<_>>()));
        println!("{}", row("same file, signatures match", &sym.iter().copied().filter(|f| f.same_file && f.flag).collect::<Vec<_>>()));
        let mut kinds: BTreeMap<String, Vec<&Finding>> = BTreeMap::new();
        for f in &sym {
            kinds.entry(f.what.split(' ').next().unwrap_or("").to_string()).or_default().push(f);
        }
        for f in sym.iter().filter(|f| f.same_lang) {
            kinds.entry(format!("same language, {}", f.what.split(' ').next().unwrap_or(""))).or_default().push(f);
        }
        for (k, v) in &kinds {
            println!("{}", row(&format!("kind {k}"), v));
        }
        println!();

        println!(
            "### Similar changes (units: a work's added lines in a file{}, hunks of ≥ {} shingles of {} tokens; lines: normalised, ≥ 10 characters, in fewer than {} works)\n\n{HEAD}",
            if o.subtract_base { " less what its base file had" } else { "" },
            o.min_shingles,
            o.k,
            o.common_works
        );
        let sim = by("similar");
        for (label, p) in [
            ("Jaccard ≥ 0.3", Box::new(|f: &Finding| f.jaccard >= 0.3) as Box<dyn Fn(&Finding) -> bool>),
            ("Jaccard ≥ 0.5", Box::new(|f: &Finding| f.jaccard >= 0.5)),
            ("Jaccard ≥ 0.7", Box::new(|f: &Finding| f.jaccard >= 0.7)),
            ("Jaccard ≥ 0.9", Box::new(|f: &Finding| f.jaccard >= 0.9)),
            ("containment ≥ 0.5", Box::new(|f: &Finding| f.containment >= 0.5)),
            ("containment ≥ 0.8", Box::new(|f: &Finding| f.containment >= 0.8)),
            ("names normalised, Jaccard ≥ 0.5", Box::new(|f: &Finding| f.jaccard_i >= 0.5)),
            ("names normalised, Jaccard ≥ 0.7", Box::new(|f: &Finding| f.jaccard_i >= 0.7)),
            ("names normalised, containment ≥ 0.8", Box::new(|f: &Finding| f.containment_i >= 0.8)),
            ("names normalised ≥ 0.7, raw < 0.3 (renamed copies?)", Box::new(|f: &Finding| f.jaccard_i >= 0.7 && f.jaccard < 0.3)),
            ("best hunk pair, Jaccard ≥ 0.3", Box::new(|f: &Finding| f.hunk_jaccard >= 0.3)),
            ("best hunk pair, Jaccard ≥ 0.5", Box::new(|f: &Finding| f.hunk_jaccard >= 0.5)),
            ("best hunk pair, Jaccard ≥ 0.7", Box::new(|f: &Finding| f.hunk_jaccard >= 0.7)),
            ("best hunk pair, Jaccard ≥ 0.9", Box::new(|f: &Finding| f.hunk_jaccard >= 0.9)),
            ("shared lines ≥ 3", Box::new(|f: &Finding| f.shared_lines >= 3)),
            ("shared lines ≥ 5", Box::new(|f: &Finding| f.shared_lines >= 5)),
            ("shared lines ≥ 10", Box::new(|f: &Finding| f.shared_lines >= 10)),
            ("best hunk pair ≥ 0.5, not the same lines edited by both", Box::new(|f: &Finding| f.hunk_jaccard >= 0.5 && !f.same_place)),
            ("best hunk pair ≥ 0.5, the same lines edited by both", Box::new(|f: &Finding| f.hunk_jaccard >= 0.5 && f.same_place)),
            ("new shared lines ≥ 3 (not in either base)", Box::new(|f: &Finding| f.shared_lines - f.shared_in_base >= 3)),
            ("new shared lines ≥ 5", Box::new(|f: &Finding| f.shared_lines - f.shared_in_base >= 5)),
            ("new shared lines ≥ 10", Box::new(|f: &Finding| f.shared_lines - f.shared_in_base >= 10)),
            ("proposed: hunk ≥ 0.5 not same place, or new shared lines ≥ 5; before the other landed", Box::new(|f: &Finding| ((f.hunk_jaccard >= 0.5 && !f.same_place) || f.shared_lines - f.shared_in_base >= 5) && !f.ctx.after_land)),
            ("hunk ≥ 0.5 or shared lines ≥ 5, before the other landed", Box::new(|f: &Finding| (f.hunk_jaccard >= 0.5 || f.shared_lines >= 5) && !f.ctx.after_land)),
            ("hunk ≥ 0.5 or shared lines ≥ 5, different files", Box::new(|f: &Finding| (f.hunk_jaccard >= 0.5 || f.shared_lines >= 5) && !f.same_file)),
            ("hunk ≥ 0.5 or shared lines ≥ 5, different languages", Box::new(|f: &Finding| (f.hunk_jaccard >= 0.5 || f.shared_lines >= 5) && !f.same_lang)),
        ] {
            println!("{}", row(label, &sim.iter().copied().filter(|f| p(f)).collect::<Vec<_>>()));
        }
        println!();

        println!("### Identical edits (≥ {} lines of ≥ 10 characters)\n\n{HEAD}", o.min_lines);
        let id = by("identical");
        println!("{}", row("all", &id));
        for w in ["same place", "same file elsewhere", "other file"] {
            println!("{}", row(w, &id.iter().copied().filter(|f| f.what == w).collect::<Vec<_>>()));
        }
        println!();

        println!(
            "### Cost\n\n| comparison | count | ns each |\n|---|---|---|\n| names (a name of one work looked up in the other's) | {} | {:.0} |\n| units, exact Jaccard on sorted shingles | {} | {:.0} |\n| units, MinHash ({} hashes) | {} | {:.0} |\n| hunks, identical text | {} | {:.0} |\n| hunks, exact Jaccard (similar) | {} | {:.0} |\n| units, shared lines (hash set) | {} | {:.0} |\n\nMinHash mean absolute error on pairs with Jaccard ≥ 0.1: {:.3}.\n",
            cost.symbol_pairs,
            cost.symbol_ns,
            cost.unit_pairs,
            cost.exact_ns,
            mascc_bench::dup::MINHASH,
            cost.unit_pairs,
            cost.minhash_ns,
            cost.identical_pairs,
            cost.identical_ns,
            cost.hunk_pairs,
            cost.hunk_ns,
            cost.unit_pairs,
            cost.lines_ns,
            cost.minhash_err
        );

        if let (Some(rev), Some(repo)) = (&at, &repo) {
            // The rows the notes count as duplicates: a name in the same language, new shared lines ≥ 3, identical edits.
            let reported = |f: &&Finding| match f.detector {
                "symbol" => f.same_lang,
                "similar" => f.shared_lines - f.shared_in_base >= 3,
                _ => true,
            };
            let mut git = Git::new(Some(Path::new(repo)));
            let fs: Vec<&Finding> = fs.iter().filter(reported).collect();
            let still: Vec<usize> = fs.iter().map(|f| still_in_both(&mut git, rev, f)).collect();
            println!("### Still in both at {rev}\n\n{} of {} reported findings (a name in the same language, new shared lines ≥ 3, identical edits) still have both copies.\n", still.iter().filter(|n| **n > 0).count(), fs.len());
            println!("| works | paths | what | still in both (names: defined; lines: how many) |\n|---|---|---|---|");
            for (f, n) in fs.iter().zip(&still) {
                let what = if f.detector == "similar" { format!("{} new shared lines", f.shared_lines - f.shared_in_base) } else { format!("{} {}", f.detector, f.what) };
                println!("| {} / {} | {} / {} | {what} | {n} |", f.labels[0], f.labels[1], f.paths[0], f.paths[1]);
            }
            println!();
        }

        if as_built {
            let t0 = std::time::Instant::now();
            let b = built(&s, repo.as_deref().map(Path::new));
            let took = t0.elapsed();
            let c = |d: &str, i: bool| b.iter().filter(|f| f.detector == d && f.interrupt == i).count();
            println!("### As built (mascc-stig-live dup.rs, replayed in time order; {:.2}s)\n", took.as_secs_f64());
            println!("| detector | pairs told | interrupt (same file) | digest |\n|---|---|---|---|");
            for d in ["names", "lines"] {
                println!("| {d} | {} | {} | {} |", c(d, true) + c(d, false), c(d, true), c(d, false));
            }
            println!("\n| works | paths | detector | what | tier |\n|---|---|---|---|---|");
            for f in &b {
                let what: String = f.what.chars().take(120).collect();
                println!("| {} / {} | {} / {} | {} | {what} | {} |", f.labels[0], f.labels[1], f.paths[0], f.paths[1], f.detector, if f.interrupt { "interrupt" } else { "digest" });
            }
            println!();
        }

        if let Some(out) = jsonl.as_mut() {
            for (k, f) in fs.iter().enumerate() {
                let mut v = serde_json::to_value(f).unwrap();
                v["store"] = name.clone().into();
                v["n"] = k.into();
                if quote.contains(&name) {
                    v["texts"] = serde_json::json!(f.texts);
                    v["detail"] = serde_json::json!(f.detail);
                }
                writeln!(out, "{v}").unwrap();
            }
        }
    }
}
