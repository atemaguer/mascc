//! Byte-for-byte parity with recorded unified diffs and changed line ranges: tests/fixtures/udiff-ts.json
//! holds random cases and their expected answers. The fixture is frozen: nothing regenerates it.

use mascc_stig_git::linediff::changed_ranges;
use mascc_stig_git::udiff::{file_diff, format_file_diff, format_stat, HunkOptions};
use serde_json::Value;

fn fixture() -> Value {
    serde_json::from_str(include_str!("fixtures/udiff-ts.json")).unwrap()
}

#[test]
fn diffs_and_ranges_match_the_typescript_build() {
    let f = fixture();
    let cases = f["cases"].as_array().unwrap();
    assert!(cases.len() >= 100);
    for (i, c) in cases.iter().enumerate() {
        let (a, b) = (c["a"].as_str(), c["b"].as_str());
        let context = c["context"].as_u64().map(|n| n as usize).unwrap_or(usize::MAX);
        let expected_path = c["diff"].as_str().unwrap().lines().next().map(|l| l.trim_start_matches("diff --git a/").split(" b/").next().unwrap().to_string());
        let path = expected_path.unwrap_or_else(|| format!("p{i}/f.txt"));
        let d = file_diff(&path, a, b, &HunkOptions { context: Some(context), ..Default::default() });
        assert_eq!(format_file_diff(&d), c["diff"].as_str().unwrap(), "case {i}");
        assert_eq!(serde_json::to_value(&d.hunks).unwrap(), c["hunks"], "case {i} hunks");
        let ranges = changed_ranges(a.unwrap_or(""), b.unwrap_or(""));
        assert_eq!(serde_json::to_value(&ranges).unwrap(), c["ranges"], "case {i} ranges");
    }
}

#[test]
fn stats_match_the_typescript_build() {
    let f = fixture();
    for (i, s) in f["stats"].as_array().unwrap().iter().enumerate() {
        let diffs: Vec<_> = s["files"]
            .as_array()
            .unwrap()
            .iter()
            .map(|d| file_diff(d["path"].as_str().unwrap(), d["a"].as_str(), d["b"].as_str(), &HunkOptions::default()))
            .collect();
        assert_eq!(format_stat(&diffs, s["width"].as_u64().unwrap() as usize), s["stat"].as_str().unwrap(), "stat {i}");
    }
}
