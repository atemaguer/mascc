//! Parse + extract time per file over a directory tree.
//! Usage: cargo run --release -p mascc-stig-lang --example timing -- crates

use std::time::Instant;

use mascc_stig_lang::*;

fn walk(dir: &std::path::Path, out: &mut Vec<(String, String)>) {
    let mut entries: Vec<_> = std::fs::read_dir(dir).unwrap().flatten().collect();
    entries.sort_by_key(|e| e.file_name());
    for e in entries {
        let p = e.path();
        if p.is_dir() {
            walk(&p, out);
        } else if lang_for(&p.to_string_lossy()).is_some() {
            out.push((p.to_string_lossy().into_owned(), std::fs::read_to_string(&p).unwrap()));
        }
    }
}

fn main() {
    let dir = std::env::args().nth(1).unwrap_or_else(|| "src".into());
    let mut files = Vec::new();
    walk(std::path::Path::new(&dir), &mut files);
    let bytes: usize = files.iter().map(|f| f.1.len()).sum();
    let rounds = 5;
    let t = Instant::now();
    for _ in 0..rounds {
        for (p, c) in &files {
            std::hint::black_box(extract_symbols(c, lang_for(p).unwrap()));
        }
    }
    let sym = t.elapsed().as_secs_f64() * 1000.0 / rounds as f64;
    let t = Instant::now();
    for _ in 0..rounds {
        for (p, c) in &files {
            let l = lang_for(p).unwrap();
            std::hint::black_box(extract_symbols(c, l));
            std::hint::black_box(interface_references(c, l));
            std::hint::black_box(mascc_stig_lang::livesymbols::contracts(c, l));
        }
    }
    let all = t.elapsed().as_secs_f64() * 1000.0 / rounds as f64;
    println!("{} files, {} KiB: symbols {:.1} ms ({:.3} ms/file); symbols+references+contracts {:.1} ms ({:.3} ms/file)", files.len(), bytes / 1024, sym, sym / files.len() as f64, all, all / files.len() as f64);
}
