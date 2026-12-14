//! Offline summaries of the live harness's saved runs, and the JavaScript formatting the
//! reports share (numbers as `String(n)` and `toFixed`, string lengths in UTF-16 units). No agent or repository
//! operations. Saved runs are read as JSON values (runs.json, as live.rs writes it): a field may be absent (a run saved
//! before it was measured) or null (unknown), and the reports keep the difference where live.rs does.

use std::collections::BTreeMap;

use serde_json::{json, Map, Value};

// ---------------------------------------------------------------- JavaScript strings and numbers

/// A string's length in UTF-16 code units (`s.length`).
pub fn js_len(s: &str) -> usize {
    s.encode_utf16().count()
}

/// `s.slice(start, end)` in UTF-16 code units (a split surrogate pair is dropped).
pub fn js_slice(s: &str, start: usize, end: usize) -> String {
    let mut out = String::new();
    let mut at = 0;
    for c in s.chars() {
        let n = c.len_utf16();
        if at >= end {
            break;
        }
        if at >= start && at + n <= end {
            out.push(c);
        }
        at += n;
    }
    out
}

/// `s.slice(-n)`: the last `n` UTF-16 code units.
pub fn js_slice_end(s: &str, n: usize) -> String {
    let len = js_len(s);
    js_slice(s, len.saturating_sub(n), len)
}

/// `String(n)`.
pub fn js_num(n: f64) -> String {
    mascc_stig_core::json::js_number(n)
}

/// `n.toFixed(digits)`: the decimal closest to n, ties away from zero (on n's exact binary value).
pub fn fixed(n: f64, digits: usize) -> String {
    if !n.is_finite() || n.abs() >= 1e21 {
        return js_num(n);
    }
    // The exact decimal expansion of |n| (an f64 has at most 1074 fraction digits), rounded by hand.
    let exact = format!("{:.1100}", n.abs());
    let (int, frac) = exact.split_once('.').unwrap_or((&exact, ""));
    let mut ds: Vec<u8> = int.bytes().chain(frac.bytes().take(digits)).map(|b| b - b'0').collect();
    if frac.as_bytes().get(digits).is_some_and(|b| *b >= b'5') {
        let mut i = ds.len();
        loop {
            if i == 0 {
                ds.insert(0, 1);
                break;
            }
            i -= 1;
            if ds[i] == 9 {
                ds[i] = 0;
            } else {
                ds[i] += 1;
                break;
            }
        }
    }
    let all: String = ds.iter().map(|d| char::from(b'0' + d)).collect();
    let (ip, fp) = all.split_at(all.len() - digits);
    let body = if digits == 0 { ip.to_string() } else { format!("{ip}.{fp}") };
    if n < 0.0 {
        format!("-{body}")
    } else {
        body
    }
}

/// A table cell as live.ts writes it: integers as `String(n)`, other numbers with two decimals, null as —.
pub fn fmt(v: &Value) -> String {
    match v {
        Value::Number(n) => {
            let x = n.as_f64().unwrap_or(0.0);
            if x.fract() == 0.0 {
                js_num(x)
            } else {
                fixed(x, 2)
            }
        }
        Value::Null => "—".into(),
        Value::String(s) => s.clone(),
        Value::Bool(b) => b.to_string(),
        other => js_string(other),
    }
}

/// `String(v)` of a JSON value.
pub fn js_string(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => "null".into(),
        Value::Number(n) => js_num(n.as_f64().unwrap_or(0.0)),
        Value::Bool(b) => b.to_string(),
        Value::Array(xs) => xs.iter().map(|x| if x.is_null() { String::new() } else { js_string(x) }).collect::<Vec<_>>().join(","),
        Value::Object(_) => "[object Object]".into(),
    }
}

/// A number as a JSON value (integral values as integers), or null.
pub fn num(n: Option<f64>) -> Value {
    n.map(mascc_stig_core::json::num).unwrap_or(Value::Null)
}

// ---------------------------------------------------------------- reading saved runs

/// `v[k]` if present and not null, as a number.
pub fn f(v: &Value, k: &str) -> Option<f64> {
    v.get(k).and_then(Value::as_f64)
}

/// `v[k]` if present (null included): None is `undefined`.
pub fn field<'a>(v: &'a Value, k: &str) -> Option<&'a Value> {
    v.get(k)
}

/// `v[k]` is present and not null (`v[k] != null`).
pub fn has(v: &Value, k: &str) -> bool {
    v.get(k).is_some_and(|x| !x.is_null())
}

/// JavaScript truthiness of `v[k]`.
pub fn truthy(v: &Value, k: &str) -> bool {
    match v.get(k) {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|x| x != 0.0 && !x.is_nan()),
        Some(Value::String(s)) => !s.is_empty(),
        Some(_) => true,
    }
}

pub fn s<'a>(v: &'a Value, k: &str) -> &'a str {
    v.get(k).and_then(Value::as_str).unwrap_or("")
}

pub fn arr<'a>(v: &'a Value, k: &str) -> &'a [Value] {
    v.get(k).and_then(Value::as_array).map(Vec::as_slice).unwrap_or(&[])
}

// ---------------------------------------------------------------- medians and ranges

pub fn median(xs: &[f64]) -> Option<f64> {
    if xs.is_empty() {
        return None;
    }
    let mut s = xs.to_vec();
    s.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let m = s.len() / 2;
    Some(if s.len() % 2 == 1 { s[m] } else { (s[m - 1] + s[m]) / 2.0 })
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Range {
    pub n: usize,
    pub median: Option<f64>,
    pub min: Option<f64>,
    pub max: Option<f64>,
}

pub fn range(values: &[Option<f64>]) -> Range {
    let xs: Vec<f64> = values.iter().flatten().copied().collect();
    Range {
        n: xs.len(),
        median: median(&xs),
        min: xs.iter().copied().reduce(f64::min),
        max: xs.iter().copied().reduce(f64::max),
    }
}

/// Distinct values in first-seen order.
pub fn distinct<T: PartialEq + Clone>(xs: impl IntoIterator<Item = T>) -> Vec<T> {
    let mut out: Vec<T> = Vec::new();
    for x in xs {
        if !out.contains(&x) {
            out.push(x);
        }
    }
    out
}

// ---------------------------------------------------------------- the headline measures

pub const HEADLINE_MEASURES: [&str; 21] = [
    "wastedRuns",
    "wastedS",
    "wastedUsd",
    "wastedSharePct",
    "fromWriteS",
    "fromLandS",
    "knownPairs",
    "awarePairs",
    "adaptedPairs",
    "probedPairs",
    "costUsd",
    "untilAllCorrectS",
    "warningsDelivered",
    "uncommittedReadsPerTask",
    "depsCommand",
    "depsWarning",
    "peerWaitsCommand",
    "peerWaitsWarning",
    "peerWaitS",
    "warnedChanged",
    "warnedDropped",
];

fn seconds(ms: Option<f64>) -> Option<f64> {
    ms.map(|x| x / 1000.0)
}

const EMPTY: Value = Value::Null;

fn metrics_field(r: &Value) -> &Value {
    r.get("metrics").unwrap_or(&EMPTY)
}

/// The disruptor-first pairs of a run (the feature is the one affected).
pub fn affected(r: &Value) -> Vec<&Value> {
    arr(r, "pairs").iter().filter(|p| s(p, "order") == "disruptor-first").collect()
}

/// A run's value of a headline measure. Awareness uses only disruptor-first pairs; None means unmeasured, never zero.
pub fn headline_value(r: &Value, k: &str) -> Option<f64> {
    let m = metrics_field(r);
    let ps = affected(r);
    let pairs = r.get("pairs").is_some_and(|p| !p.is_null());
    let u = r.get("uncommitted").filter(|u| !u.is_null() && *u != &Value::Bool(false));
    let waits = || u.map(|u| arr(u, "waits")).unwrap_or(&[]);
    let source = |w: &Value| w.get("source").and_then(Value::as_str).map(str::to_string);
    match k {
        "wastedRuns" => f(m, "wastedRuns"),
        "wastedS" => seconds(f(m, "wastedMs")),
        "wastedUsd" => f(m, "wastedCostUsd"),
        "wastedSharePct" => match (f(m, "wastedCostUsd"), f(m, "costUsd")) {
            (Some(w), Some(c)) if c > 0.0 => Some(100.0 * w / c),
            _ => None,
        },
        "fromWriteS" => range(&ps.iter().map(|p| seconds(f(p, "fromWriteMs"))).collect::<Vec<_>>()).median,
        "fromLandS" => range(&ps.iter().map(|p| seconds(f(p, "fromLandMs"))).collect::<Vec<_>>()).median,
        "knownPairs" => pairs.then_some(ps.len() as f64),
        "awarePairs" => pairs.then(|| ps.iter().filter(|p| has(p, "aware")).count() as f64),
        "adaptedPairs" => pairs.then(|| ps.iter().filter(|p| p.get("adapted") == Some(&Value::Bool(true))).count() as f64),
        "probedPairs" => pairs.then(|| ps.iter().filter(|p| !p.get("adapted").unwrap_or(&EMPTY).is_null() || p.get("adapted").is_none()).count() as f64),
        "costUsd" => f(m, "costUsd"),
        "untilAllCorrectS" => (m.get("allCorrect") == Some(&Value::Bool(true))).then(|| seconds(f(m, "untilAllCorrectMs"))).flatten(),
        "warningsDelivered" => f(r, "noticesDelivered"),
        "uncommittedReadsPerTask" => match (u, truthy(r, "tasks")) {
            (Some(u), true) => Some(f(u, "reads").unwrap_or(f64::NAN) / f(r, "tasks").unwrap_or(1.0)),
            _ => None,
        },
        "depsCommand" => u.map(|u| u.get("dependenciesBySource").and_then(|d| f(d, "command")).or_else(|| f(u, "dependencies")).unwrap_or(f64::NAN)),
        "depsWarning" => u.map(|u| u.get("dependenciesBySource").and_then(|d| f(d, "warning")).unwrap_or(0.0)),
        "peerWaitsCommand" => {
            u.map(|_| waits().iter().filter(|w| matches!(source(w).as_deref().unwrap_or("command"), "command" | "both")).count() as f64)
        }
        "peerWaitsWarning" => u.map(|_| waits().iter().filter(|w| matches!(source(w).as_deref(), Some("warning") | Some("both"))).count() as f64),
        "peerWaitS" => u.and_then(|_| range(&waits().iter().map(|w| f(w, "ms").map(|x| x / 1000.0)).collect::<Vec<_>>()).median),
        "warnedChanged" => u.and_then(|u| f(u, "warnedChanged")),
        "warnedDropped" => u.and_then(|u| f(u, "warnedDropped")),
        _ => None,
    }
}

/// Per seed (in order): the mean over its repetitions; any unknown repetition makes that seed unknown.
fn seed_values(rs: &[&Value], k: &str) -> BTreeMap<i64, Option<f64>> {
    let mut by: BTreeMap<i64, Vec<Option<f64>>> = BTreeMap::new();
    for r in rs {
        by.entry(f(r, "seed").unwrap_or(0.0) as i64).or_default().push(headline_value(r, k));
    }
    by.into_iter()
        .map(|(seed, xs)| {
            let v = if xs.iter().any(Option::is_none) { None } else { Some(xs.iter().flatten().sum::<f64>() / xs.len() as f64) };
            (seed, v)
        })
        .collect()
}

#[derive(Debug, Clone)]
pub struct HeadlineSummary {
    pub condition: String,
    pub seeds: usize,
    pub runs: usize,
    pub completed: usize,
    pub completion_measured: usize,
    pub measures: Vec<(&'static str, Range)>,
}

impl HeadlineSummary {
    pub fn measure(&self, k: &str) -> Range {
        self.measures.iter().find(|(m, _)| *m == k).map(|(_, r)| *r).expect("a headline measure")
    }
}

fn conditions(results: &[Value]) -> Vec<String> {
    distinct(results.iter().map(|r| s(r, "condition").to_string()))
}

pub fn headline_summary(results: &[Value]) -> Vec<HeadlineSummary> {
    conditions(results)
        .into_iter()
        .map(|condition| {
            let rs: Vec<&Value> = results.iter().filter(|r| s(r, "condition") == condition).collect();
            let mut measures: Vec<(&'static str, Range)> =
                HEADLINE_MEASURES.iter().map(|k| (*k, range(&seed_values(&rs, k).into_values().collect::<Vec<_>>()))).collect();
            // The headline awareness distribution is over individual known pairs, not medians of run medians.
            for (k, field) in [("fromWriteS", "fromWriteMs"), ("fromLandS", "fromLandMs")] {
                let xs: Vec<Option<f64>> = rs.iter().flat_map(|r| affected(r).into_iter().map(|p| seconds(f(p, field)))).collect();
                if let Some(m) = measures.iter_mut().find(|(m, _)| *m == k) {
                    m.1 = range(&xs);
                }
            }
            HeadlineSummary {
                seeds: distinct(rs.iter().map(|r| f(r, "seed").unwrap_or(0.0) as i64)).len(),
                runs: rs.len(),
                completed: rs.iter().filter(|r| metrics_field(r).get("allCorrect") == Some(&Value::Bool(true))).count(),
                completion_measured: rs.iter().filter(|r| has(metrics_field(r), "allCorrect")).count(),
                condition,
                measures,
            }
        })
        .collect()
}

#[derive(Debug, Clone)]
pub struct HeadlineDiff {
    pub condition: String,
    pub seeds: usize,
    pub measures: Vec<(&'static str, Range)>,
}

impl HeadlineDiff {
    pub fn measure(&self, k: &str) -> Range {
        self.measures.iter().find(|(m, _)| *m == k).map(|(_, r)| *r).expect("a headline measure")
    }
}

/// Condition minus none, paired by seed. Awareness: per-run pair median, then repetition mean, then seed difference.
pub fn headline_diffs(results: &[Value]) -> Vec<HeadlineDiff> {
    let control: Vec<&Value> = results.iter().filter(|r| s(r, "condition") == "none").collect();
    conditions(results)
        .into_iter()
        .filter(|c| c != "none" && c != "none+ci")
        .filter_map(|condition| {
            let rs: Vec<&Value> = results.iter().filter(|r| s(r, "condition") == condition).collect();
            let seeds: Vec<i64> = distinct(rs.iter().map(|r| f(r, "seed").unwrap_or(0.0) as i64))
                .into_iter()
                .filter(|sd| control.iter().any(|r| f(r, "seed").unwrap_or(0.0) as i64 == *sd))
                .collect();
            if seeds.is_empty() {
                return None;
            }
            let measures = HEADLINE_MEASURES
                .iter()
                .map(|k| {
                    let (a, b) = (seed_values(&rs, k), seed_values(&control, k));
                    let xs: Vec<Option<f64>> = seeds.iter().map(|sd| a.get(sd).copied().flatten().zip(b.get(sd).copied().flatten()).map(|(x, y)| x - y)).collect();
                    (*k, range(&xs))
                })
                .collect();
            Some(HeadlineDiff { condition, seeds: seeds.len(), measures })
        })
        .collect()
}

#[derive(Debug, Clone, PartialEq)]
pub struct NoteCounts {
    pub delivered: usize,
    pub affected: Option<usize>,
    pub noise: Option<usize>,
}

/// Recipient-based noise proxy: a paired feature is affected; every other task is noise. Count deliveries, including
/// repeats.
pub fn note_counts(r: &Value) -> Option<NoteCounts> {
    let notes = r.get("notes").filter(|n| !n.is_null())?;
    let notes = notes.as_array().map(Vec::as_slice).unwrap_or(&[]);
    if r.get("pairs").is_none_or(Value::is_null) {
        return Some(NoteCounts { delivered: notes.len(), affected: None, noise: None });
    }
    let features: Vec<f64> = arr(r, "pairs").iter().filter_map(|p| f(p, "feature")).collect();
    let n = notes.iter().filter(|note| f(note, "task").is_some_and(|t| features.contains(&t))).count();
    Some(NoteCounts { delivered: notes.len(), affected: Some(n), noise: Some(notes.len() - n) })
}

pub fn notes_summary(results: &[Value]) -> Vec<Map<String, Value>> {
    conditions(results)
        .into_iter()
        .filter(|c| c != "none" && c != "none+ci")
        .map(|condition| {
            let rs: Vec<&Value> = results.iter().filter(|r| s(r, "condition") == condition).collect();
            let counts: Vec<Option<NoteCounts>> = rs.iter().map(|r| note_counts(r)).collect();
            let sum = |k: fn(&NoteCounts) -> Option<usize>| -> Option<f64> {
                let mut n = 0.0;
                for c in &counts {
                    n += k(c.as_ref()?)? as f64;
                }
                Some(n)
            };
            let tasks = if rs.iter().all(|r| f(r, "tasks").is_some_and(|t| t > 0.0)) { Some(rs.iter().filter_map(|r| f(r, "tasks")).sum::<f64>()) } else { None };
            let per_task = |n: Option<f64>| match (n, tasks) {
                (Some(n), Some(t)) if t != 0.0 => Some(n / t),
                _ => None,
            };
            let delivered = sum(|c| Some(c.delivered));
            let aff = sum(|c| c.affected);
            let noise = sum(|c| c.noise);
            let (in_context, timeouts) = delivery(&rs);
            let mut m = Map::new();
            m.insert("condition".into(), json!(condition));
            m.insert("tasks".into(), num(tasks));
            m.insert("warnings".into(), num(delivered));
            m.insert("affected-task warnings".into(), num(aff));
            m.insert("noise warnings".into(), num(noise));
            m.insert("warnings/task".into(), num(per_task(delivered)));
            m.insert("affected/task".into(), num(per_task(aff)));
            m.insert("noise/task".into(), num(per_task(noise)));
            m.insert("in context".into(), in_context.map(Value::String).unwrap_or(Value::Null));
            m.insert("hook timeouts".into(), num(timeouts.map(|t| t as f64)));
            m
        })
        .collect()
}

/// Did the delivered warnings reach the model? `inContext`: those found in the agent's transcript, of all delivered
/// ("3/5", with the unknown ones counted apart); `timeouts`: deliveries whose hook ran past its timeout. Unmeasured:
/// None.
pub fn delivery(rs: &[&Value]) -> (Option<String>, Option<usize>) {
    let notes: Vec<&Value> = rs.iter().flat_map(|r| arr(r, "notes").iter()).collect();
    let is_bool = |n: &Value, k: &str| matches!(n.get(k), Some(Value::Bool(_)));
    let known: Vec<&&Value> = notes.iter().filter(|n| is_bool(n, "inContext")).collect();
    let unknown = notes.len() - known.len();
    let timed: Vec<&&Value> = notes.iter().filter(|n| is_bool(n, "timedOut")).collect();
    let in_context = if notes.is_empty() || known.is_empty() {
        None
    } else {
        let yes = known.iter().filter(|n| n.get("inContext") == Some(&Value::Bool(true))).count();
        Some(format!("{yes}/{}{}", notes.len(), if unknown > 0 { format!(" ({unknown} unknown)") } else { String::new() }))
    };
    let timeouts = (!timed.is_empty()).then(|| timed.iter().filter(|n| n.get("timedOut") == Some(&Value::Bool(true))).count());
    (in_context, timeouts)
}

// ---------------------------------------------------------------- the report (live.ts toMarkdown, toCsv)

/// A table row: absent cells are JavaScript's `undefined` (written "undefined", as live.ts would).
pub type Row = Map<String, Value>;

/// `ms / 1000` as live.ts's `secs`: null stays null; an absent value is NaN.
fn secs_v(v: Option<&Value>) -> Value {
    match v {
        None => Value::String("NaN".into()),
        Some(Value::Null) => Value::Null,
        Some(x) => num(x.as_f64().map(|x| x / 1000.0)),
    }
}

fn secs(ms: Option<f64>) -> Value {
    num(ms.map(|x| x / 1000.0))
}

/// Insert `v` unless it is undefined (None).
fn put(m: &mut Row, k: &str, v: Option<Value>) {
    if let Some(v) = v {
        m.insert(k.to_string(), v);
    }
}

fn cell(r: &Row, c: &str) -> String {
    r.get(c).map(fmt).unwrap_or_else(|| "undefined".into())
}

/// The efficiency metrics of a run, from its agent runs, agent starts and landings (live.ts metrics).
#[allow(clippy::too_many_arguments)]
pub fn metrics(agent_runs: &[Value], agent_starts: &[Value], landings: &[Value], counts: &Value, waste: Option<&Value>, all_correct: Option<bool>) -> Row {
    let to_land = land_times(agent_starts, landings);
    let makespan = landings.iter().filter_map(|l| f(l, "atMs")).reduce(f64::max);
    let sum = |k: &str| agent_runs.iter().map(|a| f(a, k).unwrap_or(0.0)).sum::<f64>();
    let cost = if agent_runs.iter().any(|a| a.get("costUsd") == Some(&Value::Null)) { None } else { Some(sum("costUsd")) };
    let kind = |k: &str| agent_runs.iter().filter(|a| s(a, "kind") == k).count() as f64;
    let correct = counts.get("correct").cloned();
    let mut m = Row::new();
    m.insert("makespanMs".into(), num(makespan));
    m.insert("landMedianMs".into(), num(median(&to_land)));
    m.insert("landMaxMs".into(), num(to_land.iter().copied().reduce(f64::max)));
    m.insert("agentMs".into(), num(Some(sum("ms"))));
    m.insert("agentRuns".into(), json!(agent_runs.len()));
    m.insert("repairs".into(), num(Some(kind("repair"))));
    m.insert("redos".into(), num(Some(kind("redo"))));
    m.insert("turns".into(), num(Some(sum("turns"))));
    m.insert("inputTokens".into(), num(Some(sum("inputTokens"))));
    m.insert("outputTokens".into(), num(Some(sum("outputTokens"))));
    m.insert("cacheReadTokens".into(), num(Some(sum("cacheReadTokens"))));
    m.insert("cacheCreationTokens".into(), num(Some(sum("cacheCreationTokens"))));
    m.insert("costUsd".into(), num(cost));
    for k in ["correct", "broken", "brokenFixed"] {
        put(&mut m, k, counts.get(k).cloned());
    }
    m.insert("brokenPassedVisible".into(), num(Some(f(counts, "brokenPassedVisible").unwrap_or(0.0))));
    for k in ["conflicts", "rejections", "givenUp"] {
        put(&mut m, k, counts.get(k).cloned());
    }
    let c = correct.as_ref().and_then(Value::as_f64).unwrap_or(f64::NAN);
    m.insert("correctPerHour".into(), num(makespan.filter(|x| *x != 0.0).map(|ms| c / (ms / 3_600_000.0))));
    m.insert("correctPerUsd".into(), num(cost.filter(|x| *x > 0.0).map(|x| c / x)));
    let total = waste.and_then(|w| w.get("total"));
    let wf = |k: &str| total.and_then(|t| f(t, k));
    m.insert("wastedRuns".into(), num(wf("wastedRuns")));
    m.insert("wastedMs".into(), num(wf("wastedMs")));
    m.insert("wastedCostUsd".into(), if waste.is_some() { total.and_then(|t| t.get("wastedCostUsd")).cloned().unwrap_or(Value::Null) } else { Value::Null });
    m.insert("wastedInputTokens".into(), num(wf("wastedInputTokens")));
    m.insert("wastedOutputTokens".into(), num(wf("wastedOutputTokens")));
    m.insert("allCorrect".into(), all_correct.map(Value::Bool).unwrap_or(Value::Null));
    m.insert("untilAllCorrectMs".into(), if all_correct == Some(true) { num(makespan) } else { Value::Null });
    m
}

/// Per correct landing: the time from its task's first agent start.
fn land_times(agent_starts: &[Value], landings: &[Value]) -> Vec<f64> {
    let mut first: BTreeMap<i64, f64> = BTreeMap::new();
    for st in agent_starts {
        let t = f(st, "task").unwrap_or(0.0) as i64;
        let at = f(st, "atMs").unwrap_or(0.0);
        let e = first.entry(t).or_insert(f64::INFINITY);
        *e = e.min(at);
    }
    landings.iter().map(|l| f(l, "atMs").unwrap_or(0.0) - first.get(&(f(l, "task").unwrap_or(0.0) as i64)).copied().unwrap_or(0.0)).collect()
}

/// The table's columns: per run in results.csv and report.md, and per condition (over its runs) in report.md.
pub const COLUMNS: [&str; 31] = [
    "condition",
    "rep",
    "correct",
    "broken",
    "brokenFixed",
    "brokenPassedVisible",
    "conflicts",
    "rejections",
    "givenUp",
    "agentRuns",
    "repairs",
    "redos",
    "turns",
    "makespanS",
    "landMedianS",
    "landMaxS",
    "agentS",
    "inputTokens",
    "outputTokens",
    "cacheReadTokens",
    "cacheCreationTokens",
    "costUsd",
    "wastedRuns",
    "wastedS",
    "wastedUsd",
    "wastedInputTokens",
    "wastedOutputTokens",
    "allCorrect",
    "untilAllCorrectS",
    "correctPerHour",
    "correctPerUsd",
];
/// Per run, after COLUMNS: which seed, and where in its block the run was (the counterbalanced order).
pub const RUN_COLUMNS: [&str; 5] = ["agent", "seed", "block", "pos", "sandboxDenials"];

fn null_if_undefined(v: Option<&Value>) -> Value {
    v.cloned().unwrap_or(Value::Null)
}

fn row(condition: &str, rep: Value, m: &Value) -> Row {
    let mut r = Row::new();
    r.insert("condition".into(), json!(condition));
    r.insert("rep".into(), rep);
    for k in ["correct", "broken", "brokenFixed"] {
        put(&mut r, k, m.get(k).cloned());
    }
    r.insert("brokenPassedVisible".into(), num(Some(f(m, "brokenPassedVisible").unwrap_or(0.0))));
    for k in ["conflicts", "rejections", "givenUp", "agentRuns", "repairs", "redos", "turns"] {
        put(&mut r, k, m.get(k).cloned());
    }
    r.insert("makespanS".into(), secs_v(m.get("makespanMs")));
    r.insert("landMedianS".into(), secs_v(m.get("landMedianMs")));
    r.insert("landMaxS".into(), secs_v(m.get("landMaxMs")));
    r.insert("agentS".into(), secs_v(m.get("agentMs")));
    for k in ["inputTokens", "outputTokens", "cacheReadTokens", "cacheCreationTokens", "costUsd"] {
        put(&mut r, k, m.get(k).cloned());
    }
    r.insert("wastedRuns".into(), null_if_undefined(m.get("wastedRuns")));
    r.insert("wastedS".into(), secs(f(m, "wastedMs")));
    r.insert("wastedUsd".into(), null_if_undefined(m.get("wastedCostUsd")));
    r.insert("wastedInputTokens".into(), null_if_undefined(m.get("wastedInputTokens")));
    r.insert("wastedOutputTokens".into(), null_if_undefined(m.get("wastedOutputTokens")));
    r.insert(
        "allCorrect".into(),
        match m.get("allCorrect") {
            None | Some(Value::Null) => Value::Null,
            Some(v) => json!(if is_truthy(v) { "yes" } else { "no" }),
        },
    );
    r.insert("untilAllCorrectS".into(), secs(f(m, "untilAllCorrectMs")));
    put(&mut r, "correctPerHour", m.get("correctPerHour").cloned());
    put(&mut r, "correctPerUsd", m.get("correctPerUsd").cloned());
    r
}

fn is_truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|x| x != 0.0),
        Value::String(s) => !s.is_empty(),
        _ => true,
    }
}

/// `String(v)` of a field that may be absent ("undefined").
fn js_field(v: &Value, k: &str) -> String {
    v.get(k).map(js_string).unwrap_or_else(|| "undefined".into())
}

/// One row per run, numbered by repetition within its condition and seed.
pub fn run_rows(results: &[Value]) -> Vec<Row> {
    let mut seen: BTreeMap<String, usize> = BTreeMap::new();
    results
        .iter()
        .map(|r| {
            let key = format!("{}\0{}\0{}\0{}\0{}", js_field(r, "agent"), js_field(r, "model"), settings_of(r), js_field(r, "condition"), js_field(r, "seed"));
            let n = seen.get(&key).copied().unwrap_or(0) + 1;
            seen.insert(key, n);
            let mut row = row(s(r, "condition"), json!(n), metrics_of(r));
            put(&mut row, "agent", r.get("agent").cloned());
            put(&mut row, "seed", r.get("seed").cloned());
            row.insert("block".into(), null_if_undefined(r.get("block")));
            row.insert("pos".into(), null_if_undefined(r.get("position")));
            row.insert("sandboxDenials".into(), r.get("sandboxDenials").and_then(Value::as_array).map(|d| json!(d.len())).unwrap_or(Value::Null));
            row.insert("delayS".into(), null_if_undefined(r.get("delayS")));
            row.insert("relevance".into(), if has(r, "relevance") { json!(relevance_of(r)) } else { Value::Null });
            row
        })
        .collect()
}

fn metrics_of(r: &Value) -> &Value {
    r.get("metrics").unwrap_or(&EMPTY_OBJECT)
}

static EMPTY_OBJECT: Value = Value::Null;

/// One row per condition: counts, times, tokens and cost summed over its runs (makespan too), so the rates are pooled.
pub fn condition_rows(results: &[Value]) -> Vec<Row> {
    conditions(results)
        .into_iter()
        .map(|condition| {
            let rs: Vec<&Value> = results.iter().filter(|r| s(r, "condition") == condition).collect();
            let runs: Vec<Value> = rs.iter().flat_map(|r| arr(r, "agentRuns").iter().cloned()).collect();
            let zero = json!({"correct": 0, "broken": 0, "brokenFixed": 0, "conflicts": 0, "rejections": 0, "givenUp": 0});
            let mut m = metrics(&runs, &[], &[], &zero, None, None);
            let add = |k: &str| rs.iter().map(|r| f(metrics_of(r), k).unwrap_or(0.0)).sum::<f64>();
            let spans: Vec<f64> = rs.iter().filter_map(|r| f(metrics_of(r), "makespanMs")).collect();
            let lands: Vec<f64> = rs.iter().flat_map(|r| land_times(arr(r, "agentStarts"), arr(r, "landings"))).collect();
            let makespan = if spans.is_empty() { None } else { Some(spans.iter().sum::<f64>()) };
            let correct = add("correct");
            // Wasted work, summed over the runs (null if any run lacks it); every run all correct, and the summed time until then.
            let wsum = |k: &str| if rs.iter().any(|r| !has(metrics_of(r), k)) { None } else { Some(rs.iter().filter_map(|r| f(metrics_of(r), k)).sum::<f64>()) };
            let all = if rs.iter().any(|r| !has(metrics_of(r), "allCorrect")) { None } else { Some(rs.iter().all(|r| truthy(metrics_of(r), "allCorrect"))) };
            let cost = f(&Value::Object(m.clone()), "costUsd");
            m.insert("makespanMs".into(), num(makespan));
            m.insert("landMedianMs".into(), num(median(&lands)));
            m.insert("landMaxMs".into(), num(lands.iter().copied().reduce(f64::max)));
            for (k, w) in [("wastedRuns", "wastedRuns"), ("wastedMs", "wastedMs"), ("wastedCostUsd", "wastedCostUsd"), ("wastedInputTokens", "wastedInputTokens"), ("wastedOutputTokens", "wastedOutputTokens")] {
                m.insert(k.into(), num(wsum(w)));
            }
            m.insert("allCorrect".into(), all.map(Value::Bool).unwrap_or(Value::Null));
            m.insert("untilAllCorrectMs".into(), if all == Some(true) { num(makespan) } else { Value::Null });
            m.insert("correct".into(), num(Some(correct)));
            for k in ["broken", "brokenFixed", "brokenPassedVisible", "conflicts", "rejections", "givenUp"] {
                m.insert(k.into(), num(Some(add(k))));
            }
            m.insert("correctPerHour".into(), num(makespan.filter(|x| *x != 0.0).map(|ms| correct / (ms / 3_600_000.0))));
            m.insert("correctPerUsd".into(), num(cost.filter(|x| *x > 0.0).map(|x| correct / x)));
            row(&condition, json!(format!("{} run{}", rs.len(), if rs.len() == 1 { "" } else { "s" })), &Value::Object(m))
        })
        .collect()
}

/// What the spread over seeds and the paired differences are taken of.
pub const MEASURES: [&str; 4] = ["correct", "broken", "makespanS", "costUsd"];

fn measure(r: &Value, k: &str) -> Option<f64> {
    let m = metrics_of(r);
    match k {
        "makespanS" => f(m, "makespanMs").map(|x| x / 1000.0),
        other => f(m, other),
    }
}

/// A condition's value of a measure per seed: the mean over that seed's repetitions (None if any of them is null).
pub fn per_seed(results: &[Value], condition: &str, k: &str) -> BTreeMap<i64, Option<f64>> {
    let mut by: BTreeMap<i64, Vec<Option<f64>>> = BTreeMap::new();
    for r in results.iter().filter(|r| s(r, "condition") == condition) {
        by.entry(f(r, "seed").unwrap_or(0.0) as i64).or_default().push(measure(r, k));
    }
    by.into_iter().map(|(sd, xs)| (sd, if xs.iter().any(Option::is_none) { None } else { Some(xs.iter().flatten().sum::<f64>() / xs.len() as f64) })).collect()
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Spread {
    pub seeds: usize,
    pub median: Option<f64>,
    pub min: Option<f64>,
    pub max: Option<f64>,
}

/// Per condition and measure: the median and min–max over seeds of the per-seed values.
pub fn spread(results: &[Value]) -> Vec<(String, Vec<(&'static str, Spread)>)> {
    conditions(results)
        .into_iter()
        .map(|c| {
            let ms = MEASURES
                .iter()
                .map(|k| {
                    let all: Vec<Option<f64>> = per_seed(results, &c, k).into_values().collect();
                    let r = range(&all);
                    (*k, Spread { seeds: all.len(), median: r.median, min: r.min, max: r.max })
                })
                .collect();
            (c, ms)
        })
        .collect()
}

#[derive(Debug, Clone, PartialEq)]
pub struct PairedDiff {
    pub condition: String,
    pub vs: String,
    /// None: the median row.
    pub seed: Option<i64>,
    pub diff: Vec<(&'static str, Option<f64>)>,
}

/// The no-mascc controls (live.ts CONTROLS).
pub const CONTROL_NAMES: [&str; 2] = ["none", "none+ci"];

/// For each mascc condition against each control in the results: condition minus control, per seed both ran, and the
/// median.
pub fn paired_diffs(results: &[Value]) -> Vec<PairedDiff> {
    let names = conditions(results);
    let mut out = Vec::new();
    for vs in names.iter().filter(|c| CONTROL_NAMES.contains(&c.as_str())) {
        for condition in names.iter().filter(|c| !CONTROL_NAMES.contains(&c.as_str())) {
            type PerSeed = BTreeMap<i64, Option<f64>>;
            let per: Vec<(&str, PerSeed, PerSeed)> =
                MEASURES.iter().map(|k| (*k, per_seed(results, condition, k), per_seed(results, vs, k))).collect();
            let seeds: Vec<i64> = per[0].1.keys().filter(|sd| per[0].2.contains_key(sd)).copied().collect();
            let rows: Vec<PairedDiff> = seeds
                .iter()
                .map(|sd| PairedDiff {
                    condition: condition.clone(),
                    vs: vs.clone(),
                    seed: Some(*sd),
                    diff: per.iter().map(|(k, a, b)| (*k, a.get(sd).copied().flatten().zip(b.get(sd).copied().flatten()).map(|(x, y)| x - y))).collect(),
                })
                .collect();
            if rows.is_empty() {
                continue;
            }
            let med = MEASURES
                .iter()
                .enumerate()
                .map(|(i, k)| (*k, median(&rows.iter().filter_map(|r| r.diff[i].1).collect::<Vec<_>>())))
                .collect();
            out.extend(rows);
            out.push(PairedDiff { condition: condition.clone(), vs: vs.clone(), seed: None, diff: med });
        }
    }
    out
}

fn signed(v: Option<f64>) -> String {
    match v {
        None => "—".into(),
        Some(x) => format!("{}{}", if x > 0.0 { "+" } else { "" }, fmt(&num(Some(x)))),
    }
}

pub fn to_csv(results: &[Value]) -> String {
    let mut cols: Vec<&str> = COLUMNS.iter().chain(RUN_COLUMNS.iter()).copied().collect();
    // --delay: the news delay of each run (a column only when some run has one).
    if results.iter().any(|r| has(r, "delayS")) {
        cols.push("delayS");
    }
    // --relevance: the mode of each run (a column only when some run set one; `default`: not set).
    if results.iter().any(|r| has(r, "relevance")) {
        cols.push("relevance");
    }
    let mut lines = vec![cols.join(",")];
    for r in run_rows(results) {
        lines.push(cols.iter().map(|c| if r.get(*c) == Some(&Value::Null) { String::new() } else { cell(&r, c) }).collect::<Vec<_>>().join(","));
    }
    lines.join("\n") + "\n"
}

/// A run's workload settings (runs saved before they existed had the defaults).
pub fn settings_of(r: &Value) -> String {
    let delay = match f(r, "delayS") {
        Some(d) if d > 0.0 => format!(", news delay {} s", js_num(d)),
        _ => String::new(),
    };
    let relevance = if has(r, "relevance") { format!(", relevance {}", relevance_of(r)) } else { String::new() };
    format!("{}{delay}{relevance}", workload_settings_of(r))
}

/// The workload settings without the news delay: the runs one "value against delay" table compares.
pub fn workload_settings_of(r: &Value) -> String {
    let or = |k: &str, d: &str| match r.get(k) {
        None | Some(Value::Null) => d.to_string(),
        Some(v) => js_string(v),
    };
    // Claude's tool allowlist changes what its agent can do: a version other than the first gets its own tables.
    let allowlist = match r.get("allowlistVersion").and_then(Value::as_f64) {
        Some(v) if js_field(r, "agent") == "claude" && v != 1.0 => format!(", allowlist v{}", js_num(v)),
        _ => String::new(),
    };
    format!("tests {} s, coverage {}{allowlist}", or("testSeconds", "0"), or("coverage", "1"))
}

// ---------------------------------------------------------------- value against delay (--delay)

/// The "value against delay" table's columns (live and sim).
pub const DELAY_COLUMNS: [&str; 12] =
    ["condition", "delayS", "runs", "awarenessS", "aware", "adaptedBeforeIntegrating", "wastedRuns", "wastedS", "rejections", "wouldPass", "broken", "untilAllCorrectS"];

/// One row of the table, from per-run values (None: not measured in that run).
pub struct DelayRun {
    pub awareness_s: Vec<f64>,
    pub aware: Option<(f64, f64)>,
    pub adapted: Option<(f64, f64)>,
    pub wasted_runs: Option<f64>,
    pub wasted_s: Option<f64>,
    pub rejections: f64,
    pub would_pass: Option<(f64, f64)>,
    pub broken: f64,
    pub until_all_correct_s: Option<f64>,
}

fn ratio(xs: &[Option<(f64, f64)>]) -> Value {
    let got: Vec<(f64, f64)> = xs.iter().flatten().copied().collect();
    if got.is_empty() {
        return Value::Null;
    }
    let (a, b) = got.iter().fold((0.0, 0.0), |(a, b), (x, y)| (a + x, b + y));
    json!(format!("{}/{}", js_num(a), js_num(b)))
}

fn mean_of(xs: &[Option<f64>]) -> Value {
    let got: Vec<f64> = xs.iter().flatten().copied().collect();
    if got.is_empty() {
        return Value::Null;
    }
    num(Some(got.iter().sum::<f64>() / got.len() as f64))
}

/// A row of the "value against delay" table over the runs of one condition and delay.
pub fn delay_row(condition: &str, delay_s: f64, runs: &[DelayRun]) -> Row {
    let mut r = Row::new();
    let all: Vec<f64> = runs.iter().flat_map(|x| x.awareness_s.iter().copied()).collect();
    let aw = range(&all.iter().map(|x| Some(*x)).collect::<Vec<_>>());
    r.insert("condition".into(), json!(label(condition)));
    r.insert("delayS".into(), num(Some(delay_s)));
    r.insert("runs".into(), json!(runs.len()));
    r.insert("awarenessS".into(), if all.is_empty() { Value::Null } else { json!(show_range(&aw, false)) });
    r.insert("aware".into(), ratio(&runs.iter().map(|x| x.aware).collect::<Vec<_>>()));
    r.insert("adaptedBeforeIntegrating".into(), ratio(&runs.iter().map(|x| x.adapted).collect::<Vec<_>>()));
    r.insert("wastedRuns".into(), mean_of(&runs.iter().map(|x| x.wasted_runs).collect::<Vec<_>>()));
    r.insert("wastedS".into(), mean_of(&runs.iter().map(|x| x.wasted_s).collect::<Vec<_>>()));
    r.insert("rejections".into(), mean_of(&runs.iter().map(|x| Some(x.rejections)).collect::<Vec<_>>()));
    r.insert("wouldPass".into(), ratio(&runs.iter().map(|x| x.would_pass).collect::<Vec<_>>()));
    r.insert("broken".into(), num(Some(runs.iter().map(|x| x.broken).sum())));
    let done: Vec<Option<f64>> = runs.iter().map(|x| x.until_all_correct_s).collect();
    let n = done.iter().flatten().count();
    let med = range(&done).median;
    r.insert(
        "untilAllCorrectS".into(),
        json!(format!("{} ({n}/{} runs)", med.map(|m| fixed(m, 1)).unwrap_or_else(|| "—".into()), runs.len())),
    );
    r
}

/// The "value against delay" section: the rows, and what they mean (`sim`: the simulated sweep's words).
pub fn delay_markdown(rows: &[Row], sim: bool) -> Vec<String> {
    let mut out = vec!["### Value against delay".to_string(), String::new()];
    out.extend(table(&DELAY_COLUMNS, rows));
    out.push(String::new());
    out.push(
        "*delayS* = `--delay`: what an agent learns about other agents (a peer's uncommitted write, a peer's landing and the sync after it, every queued warning) reaches it only once that activity is this many seconds old (mascc's test-only `MASCC_TEST_NEWS_DELAY_MS`); the landing check is never delayed. *broken* must stay 0 under the landing check at every delay. *runs* = runs of this condition and delay.".into(),
    );
    if sim {
        out.push("Simulated time: every scripted tool call of an agent takes *callSeconds* (`--call-seconds`), so the run's clock advances callSeconds / agents per step; the delays and every time here are in that clock. *awarenessS* = median (min–max) over caller tasks that a warning told their target's new signature, from the signature change to that warning; *aware* = such callers / callers whose target's signature a peer changed before they integrated; *adaptedBeforeIntegrating* = integration attempts whose call followed a signature a warning announced / attempts of callers whose target a peer changed before they integrated (summed over runs); *wastedRuns* = redone attempts per run; *wastedS* = (work − tasks) × task-seconds per run (the projection's agent time); *rejections* = landing-check rejections per run; *wouldPass* is not measured in the sim (—); *broken* = broken integrations, summed; *untilAllCorrectS* = median simulated seconds to the last correct integration over the runs where every task ended correct (how many in parentheses).".into());
    } else {
        out.push("*awarenessS* = median (min–max) of *fromWriteS* over disruptor-first pairs with a measured time, from the disruptor's first write to the feature agent's first knowledge of it; *aware* = such pairs / known disruptor-first pairs; *adaptedBeforeIntegrating* = adapted pairs / probed pairs (the feature's code at its first integration attempt passes, merged onto main after the disruptor landed); *wastedRuns*, *wastedS* = mean per run; *rejections* = mean per run; *wouldPass* = rejections that would have passed / rejections probed, summed; *broken* = broken landings, summed; *untilAllCorrectS* = median over the runs where every task ended correct (how many in parentheses). Sums are over runs.".into());
    }
    out.push(String::new());
    out
}

/// The live runs' "value against delay" rows: per agent, model and workload settings, condition and delay (runs
/// without `delayS` count as delay 0). Empty unless some run has a positive delay or several delays were run.
pub fn live_delay_rows(results: &[Value]) -> Vec<(String, Vec<Row>)> {
    let delays: Vec<f64> = distinct(results.iter().filter_map(|r| f(r, "delayS")));
    if !results.iter().any(|r| has(r, "delayS")) || (delays.len() < 2 && delays.iter().all(|d| *d == 0.0)) {
        return vec![];
    }
    let mut groups: Vec<(String, Vec<&Value>)> = Vec::new();
    for r in results {
        let key = format!("Agent {}, model {}, {}", js_field(r, "agent"), js_field(r, "model"), workload_settings_of(r));
        match groups.iter_mut().find(|(k, _)| *k == key) {
            Some((_, rs)) => rs.push(r),
            None => groups.push((key, vec![r])),
        }
    }
    groups
        .into_iter()
        .map(|(key, rs)| {
            let mut cells: Vec<(String, f64, Vec<&Value>)> = Vec::new();
            for r in rs {
                let (c, d) = (s(r, "condition").to_string(), f(r, "delayS").unwrap_or(0.0));
                match cells.iter_mut().find(|(x, y, _)| *x == c && *y == d) {
                    Some((_, _, v)) => v.push(r),
                    None => cells.push((c, d, vec![r])),
                }
            }
            cells.sort_by(|a, b| rank(&a.0).cmp(&rank(&b.0)).then(a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal)));
            let rows = cells
                .iter()
                .map(|(c, d, rs)| {
                    let runs: Vec<DelayRun> = rs
                        .iter()
                        .map(|r| {
                            let ps = affected(r);
                            let pairs = headline_value(r, "knownPairs").is_some();
                            DelayRun {
                                awareness_s: ps.iter().filter_map(|p| seconds(f(p, "fromWriteMs"))).collect(),
                                aware: pairs.then(|| (headline_value(r, "awarePairs").unwrap_or(0.0), headline_value(r, "knownPairs").unwrap_or(0.0))),
                                adapted: pairs.then(|| (headline_value(r, "adaptedPairs").unwrap_or(0.0), headline_value(r, "probedPairs").unwrap_or(0.0))),
                                wasted_runs: headline_value(r, "wastedRuns"),
                                wasted_s: headline_value(r, "wastedS"),
                                rejections: f(r, "rejections").unwrap_or(0.0),
                                would_pass: Some((f(r, "rejectionsThatWouldHavePassed").unwrap_or(0.0), f(r, "rejectionsProbed").unwrap_or(0.0))),
                                broken: f(r, "broken").unwrap_or(0.0),
                                until_all_correct_s: headline_value(r, "untilAllCorrectS"),
                            }
                        })
                        .collect();
                    delay_row(c, *d, &runs)
                })
                .collect();
            (key, rows)
        })
        .collect()
}

// ---------------------------------------------------------------- relevance modes (--relevance)

/// Characters of warning text a run delivered: what the hooks printed (the deliveries' whole texts, as mascc recorded
/// them), else, for runs before mascc recorded it, the warning sentences.
pub fn delivered_chars(notes: &[Value]) -> f64 {
    if notes.iter().any(|n| f(n, "deliveredChars").is_some()) {
        return notes.iter().map(|n| f(n, "deliveryChars").unwrap_or(0.0)).sum();
    }
    notes.iter().map(|n| s(n, "message").chars().count() as f64).sum()
}

/// The table of what warnings cost.
pub const COST_COLUMNS: [&str; 12] =
    ["condition", "runs", "warnings", "tokens/task", "tokens/warning", "sentence tokens/warning", "in context", "lines", "file", "names", "symbol", "other"];

/// Per condition: tokens of the warning text delivered (per task, per warning), the sentence alone, whether it reached
/// the model, and the warnings by how they matched. Conditions without warnings are left out.
pub fn cost_rows(results: &[Value]) -> Vec<Row> {
    conditions(results)
        .into_iter()
        .filter_map(|condition| {
            let rs: Vec<&Value> = results.iter().filter(|r| s(r, "condition") == condition).collect();
            let notes: Vec<&Value> = rs.iter().flat_map(|r| arr(r, "notes").iter()).collect();
            if notes.is_empty() {
                return None;
            }
            let tasks: f64 = rs.iter().filter_map(|r| f(r, "tasks")).sum();
            let measured = notes.iter().any(|n| f(n, "deliveredTokens").is_some());
            let tokens: f64 = notes.iter().map(|n| f(n, "deliveryTokens").unwrap_or(0.0)).sum();
            let sentence: f64 = notes.iter().map(|n| s(n, "message").encode_utf16().count().div_ceil(4) as f64).sum();
            let w = notes.len() as f64;
            let mut x = Row::new();
            x.insert("condition".into(), json!(label(&condition)));
            x.insert("runs".into(), json!(rs.len()));
            x.insert("warnings".into(), num(Some(w)));
            x.insert("tokens/task".into(), num((measured && tasks > 0.0).then(|| (tokens / tasks).round())));
            x.insert("tokens/warning".into(), num(measured.then(|| (tokens / w).round())));
            x.insert("sentence tokens/warning".into(), num(Some((sentence / w).round())));
            x.insert("in context".into(), delivery(&rs).0.map(Value::String).unwrap_or(Value::Null));
            for k in ["lines", "file", "names", "symbol"] {
                x.insert(k.into(), num(measured.then(|| notes.iter().filter(|n| s(n, "matched") == k).count() as f64)));
            }
            let known = ["lines", "file", "names", "symbol"];
            x.insert("other".into(), num(measured.then(|| notes.iter().filter(|n| !known.contains(&s(n, "matched"))).count() as f64)));
            Some(x)
        })
        .collect()
}

/// The "relevance" table's columns (live and sim).
pub const RELEVANCE_COLUMNS: [&str; 14] = [
    "condition",
    "relevance",
    "runs",
    "warnings/task",
    "noise share",
    "warning tokens/task",
    "adaptedBeforeIntegrating",
    "wastedRuns",
    "wastedS",
    "rejections",
    "wouldPass",
    "broken",
    "allCorrect",
    "cost",
];

/// One run's values for the relevance table (None: not measured in that run).
pub struct RelevanceRun {
    pub tasks: f64,
    pub warnings: Option<f64>,
    /// Warnings delivered to tasks that are not a feature in a known pair.
    pub noise: Option<f64>,
    /// Characters of warning text delivered (tokens ≈ characters / 4).
    pub chars: Option<f64>,
    pub adapted: Option<(f64, f64)>,
    pub wasted_runs: Option<f64>,
    pub wasted_s: Option<f64>,
    pub rejections: f64,
    pub would_pass: Option<(f64, f64)>,
    pub broken: f64,
    pub all_correct: Option<bool>,
    pub cost: Option<f64>,
}

/// A row of the relevance table over the runs of one condition and mode.
pub fn relevance_row(condition: &str, mode: &str, runs: &[RelevanceRun]) -> Row {
    let mut r = Row::new();
    let sum = |f: &dyn Fn(&RelevanceRun) -> Option<f64>| -> Option<f64> {
        runs.iter().map(f).sum::<Option<f64>>()
    };
    let tasks: f64 = runs.iter().map(|x| x.tasks).sum();
    let per_task = |n: Option<f64>| n.filter(|_| tasks > 0.0).map(|n| n / tasks);
    let warnings = sum(&|x| x.warnings);
    r.insert("condition".into(), json!(label(condition)));
    r.insert("relevance".into(), json!(mode));
    r.insert("runs".into(), json!(runs.len()));
    r.insert("warnings/task".into(), num(per_task(warnings)));
    let noise = match (sum(&|x| x.noise), warnings) {
        (Some(n), Some(w)) if w > 0.0 => json!(format!("{}%", fixed(100.0 * n / w, 0))),
        (Some(_), Some(_)) => json!("0/0"),
        _ => Value::Null,
    };
    r.insert("noise share".into(), noise);
    r.insert(
        "warning tokens/task".into(),
        num(per_task(sum(&|x| x.chars)).map(|c| (c / 4.0).round())),
    );
    r.insert(
        "adaptedBeforeIntegrating".into(),
        ratio(&runs.iter().map(|x| x.adapted).collect::<Vec<_>>()),
    );
    r.insert(
        "wastedRuns".into(),
        mean_of(&runs.iter().map(|x| x.wasted_runs).collect::<Vec<_>>()),
    );
    r.insert(
        "wastedS".into(),
        mean_of(&runs.iter().map(|x| x.wasted_s).collect::<Vec<_>>()),
    );
    r.insert(
        "rejections".into(),
        mean_of(&runs.iter().map(|x| Some(x.rejections)).collect::<Vec<_>>()),
    );
    r.insert(
        "wouldPass".into(),
        ratio(&runs.iter().map(|x| x.would_pass).collect::<Vec<_>>()),
    );
    r.insert(
        "broken".into(),
        num(Some(runs.iter().map(|x| x.broken).sum())),
    );
    let known: Vec<bool> = runs.iter().filter_map(|x| x.all_correct).collect();
    r.insert(
        "allCorrect".into(),
        if known.is_empty() {
            Value::Null
        } else {
            json!(format!(
                "{}/{}",
                known.iter().filter(|b| **b).count(),
                known.len()
            ))
        },
    );
    r.insert(
        "cost".into(),
        mean_of(&runs.iter().map(|x| x.cost).collect::<Vec<_>>()),
    );
    r
}

/// The relevance section: the rows, and what they mean (`sim`: the sim's words for its columns).
pub fn relevance_markdown(rows: &[Row], sim: bool) -> Vec<String> {
    let mut out = vec!["### Relevance".to_string(), String::new()];
    out.extend(table(&RELEVANCE_COLUMNS, rows));
    out.push(String::new());
    out.push("*relevance* = `--relevance`: the policy's `warn.relevance`, which decides which changes are delivered to an agent as warnings (*default*: not set, mascc's default). *warnings/task* = warnings delivered, including repeats, divided by all tasks of these runs; *noise share* = the share of them delivered to tasks that are not a feature of a known pair (disruptors, features nothing changes); *warning tokens/task* = characters of the warning text the hooks printed / 4, per task (live: as mascc recorded it at delivery, each warning's sentence, envelope and hunks and each delivery's header; runs with a mascc before 2026-11-26: the sentences alone; sim: the hooks' whole context); *broken* = broken landings, summed; *allCorrect* = runs where every task ended correctly on main.".into());
    if sim {
        out.push("Sim: the warning text is the whole context the hook gave the agent. *adaptedBeforeIntegrating* = disruptor-first pairs whose feature's first integration landed correctly / disruptor-first pairs; *wastedRuns* = redone attempts per run; *wastedS* = (work − tasks) × task-seconds per run; *rejections* = landing-check rejections per run; *wouldPass* = rejections whose branch, merged onto main as it was, would have passed the oracle / rejections probed (summed); *cost* = agent work per run in task units (a redo 1, a rebase or repair recovery-cost).".into());
    } else {
        out.push("Live: the warning text is each delivered warning's message (runs.json `notes`). *adaptedBeforeIntegrating* = adapted pairs / probed pairs (as in the awareness tables); *wastedRuns*, *wastedS* = mean per run; *rejections* = landing-check rejections per run; *wouldPass* = rejections that would have passed / rejections probed (summed); *cost* = mean dollars per run (— for Codex).".into());
    }
    out.push(String::new());
    out
}

/// The live runs' relevance rows: per agent, model, workload and settings (without the mode), condition and mode.
/// Empty unless some run set a mode.
pub fn live_relevance_rows(results: &[Value]) -> Vec<(String, Vec<Row>)> {
    if !results.iter().any(|r| has(r, "relevance")) {
        return vec![];
    }
    let mut groups: Vec<(String, Vec<&Value>)> = Vec::new();
    for r in results {
        let workload = match r.get("workload") {
            None | Some(Value::Null) => "default".to_string(),
            Some(v) => js_string(v),
        };
        let delay = match f(r, "delayS") {
            Some(d) if d > 0.0 => format!(", news delay {} s", js_num(d)),
            _ => String::new(),
        };
        let key = format!(
            "Agent {}, model {}, workload {workload}, {}{delay}",
            js_field(r, "agent"),
            js_field(r, "model"),
            workload_settings_of(r)
        );
        match groups.iter_mut().find(|(k, _)| *k == key) {
            Some((_, rs)) => rs.push(r),
            None => groups.push((key, vec![r])),
        }
    }
    groups
        .into_iter()
        .map(|(key, rs)| {
            let mut cells: Vec<(String, String, Vec<&Value>)> = Vec::new();
            for r in rs {
                let (c, m) = (s(r, "condition").to_string(), relevance_of(r));
                match cells.iter_mut().find(|(x, y, _)| *x == c && *y == m) {
                    Some((_, _, v)) => v.push(r),
                    None => cells.push((c, m, vec![r])),
                }
            }
            cells.sort_by(|a, b| rank(&a.0).cmp(&rank(&b.0)).then(a.1.cmp(&b.1)));
            let rows = cells
                .iter()
                .map(|(c, m, rs)| {
                    let runs: Vec<RelevanceRun> = rs
                        .iter()
                        .map(|r| {
                            let counts = note_counts(r);
                            let pairs = headline_value(r, "knownPairs").is_some();
                            RelevanceRun {
                                tasks: f(r, "tasks").unwrap_or(0.0),
                                warnings: counts.as_ref().map(|c| c.delivered as f64),
                                noise: counts.as_ref().and_then(|c| c.noise.map(|n| n as f64)),
                                chars: r.get("notes").filter(|n| !n.is_null()).map(|_| delivered_chars(arr(r, "notes"))),
                                adapted: pairs.then(|| {
                                    (
                                        headline_value(r, "adaptedPairs").unwrap_or(0.0),
                                        headline_value(r, "probedPairs").unwrap_or(0.0),
                                    )
                                }),
                                wasted_runs: headline_value(r, "wastedRuns"),
                                wasted_s: headline_value(r, "wastedS"),
                                rejections: f(r, "rejections").unwrap_or(0.0),
                                would_pass: Some((
                                    f(r, "rejectionsThatWouldHavePassed").unwrap_or(0.0),
                                    f(r, "rejectionsProbed").unwrap_or(0.0),
                                )),
                                broken: f(r, "broken").unwrap_or(0.0),
                                all_correct: r
                                    .get("metrics")
                                    .and_then(|m| m.get("allCorrect"))
                                    .and_then(Value::as_bool),
                                cost: f(r, "costUsd"),
                            }
                        })
                        .collect();
                    relevance_row(c, m, &runs)
                })
                .collect();
            (key, rows)
        })
        .collect()
}

/// A run's `warn.relevance` mode as the report names it (`default`: the run did not set one).
pub fn relevance_of(r: &Value) -> String {
    match r.get("relevance") {
        Some(Value::String(m)) => m.clone(),
        _ => "default".into(),
    }
}

/// Results grouped by agent, model and workload settings: conditions are compared only within one group, never across
/// agents, and never across settings (a sweep's settings are different workloads).
pub struct AgentGroup {
    pub agent: String,
    pub model: String,
    pub settings: String,
    pub results: Vec<Value>,
}

pub fn by_agent(results: &[Value]) -> Vec<AgentGroup> {
    let mut out: Vec<(String, AgentGroup)> = Vec::new();
    for r in results {
        let workload = match r.get("workload") {
            None | Some(Value::Null) => "default".to_string(),
            Some(v) => js_string(v),
        };
        let long = mascc_stig_core::json::stringify(r.get("long").filter(|l| !l.is_null()).unwrap_or(&Value::Null));
        let key = format!("{}\0{}\0{}\0{workload}\0{long}", js_field(r, "agent"), js_field(r, "model"), settings_of(r));
        match out.iter_mut().find(|(k, _)| *k == key) {
            Some((_, g)) => g.results.push(r.clone()),
            None => out.push((
                key,
                AgentGroup { agent: js_field(r, "agent"), model: js_field(r, "model"), settings: settings_of(r), results: vec![r.clone()] },
            )),
        }
    }
    out.into_iter().map(|(_, g)| g).collect()
}

/// The git commands the sandbox denied in a run's Codex agent runs, from their transcripts (`read`: a transcript's
/// text by its path in runs.json, None if it is missing). None when no Codex run has a transcript.
pub fn run_denials(agent_runs: &[Value], read: &dyn Fn(&str) -> Option<String>) -> Option<Vec<Value>> {
    let mut any = false;
    let mut out = Vec::new();
    for ar in agent_runs {
        if s(ar, "agent") != "codex" || !truthy(ar, "transcript") {
            continue;
        }
        let rel = s(ar, "transcript");
        let Some(text) = read(rel) else { continue };
        any = true;
        for d in crate::transcripts::sandbox_denials(crate::live_agent::Agent::Codex, &text) {
            out.push(json!({"task": ar.get("task"), "attempt": ar.get("attempt"), "transcript": rel, "line": d.line, "command": d.command, "error": d.error}));
        }
    }
    any.then_some(out)
}

/// Fill in sandboxDenials of saved runs that lack it (saved before it was measured), from the transcripts next to
/// runs.json.
pub fn with_denials(results: Vec<Value>, dir: &std::path::Path) -> Vec<Value> {
    results
        .into_iter()
        .map(|mut r| {
            if truthy(&r, "sandboxDenials") {
                return r;
            }
            let d = run_denials(arr(&r, "agentRuns"), &|rel| std::fs::read_to_string(dir.join(rel)).ok());
            if let (Some(d), Some(o)) = (d, r.as_object_mut()) {
                o.insert("sandboxDenials".into(), Value::Array(d));
            }
            r
        })
        .collect()
}

/// JSON as `JSON.parse` reads it, numbers exactly: serde_json's default float parsing can be off in the last digit
/// (its `float_roundtrip` feature would fix that, but features are unified across the workspace and would change the
/// mascc binary's parsing too), and a merged runs.json must keep every saved number as it was.
pub fn parse_json_exact(text: &str) -> Result<Value, String> {
    struct P<'a> {
        s: &'a [u8],
        i: usize,
    }
    impl P<'_> {
        fn ws(&mut self) {
            while self.i < self.s.len() && matches!(self.s[self.i], b' ' | b'\t' | b'\n' | b'\r') {
                self.i += 1;
            }
        }
        fn err<T>(&self, what: &str) -> Result<T, String> {
            Err(format!("{what} at byte {}", self.i))
        }
        fn value(&mut self) -> Result<Value, String> {
            self.ws();
            match self.s.get(self.i) {
                Some(b'{') => {
                    self.i += 1;
                    let mut m = Map::new();
                    self.ws();
                    if self.s.get(self.i) == Some(&b'}') {
                        self.i += 1;
                        return Ok(Value::Object(m));
                    }
                    loop {
                        self.ws();
                        let k = match self.value()? {
                            Value::String(k) => k,
                            _ => return self.err("expected a key"),
                        };
                        self.ws();
                        if self.s.get(self.i) != Some(&b':') {
                            return self.err("expected ':'");
                        }
                        self.i += 1;
                        let v = self.value()?;
                        m.insert(k, v);
                        self.ws();
                        match self.s.get(self.i) {
                            Some(b',') => self.i += 1,
                            Some(b'}') => {
                                self.i += 1;
                                return Ok(Value::Object(m));
                            }
                            _ => return self.err("expected ',' or '}'"),
                        }
                    }
                }
                Some(b'[') => {
                    self.i += 1;
                    let mut a = Vec::new();
                    self.ws();
                    if self.s.get(self.i) == Some(&b']') {
                        self.i += 1;
                        return Ok(Value::Array(a));
                    }
                    loop {
                        a.push(self.value()?);
                        self.ws();
                        match self.s.get(self.i) {
                            Some(b',') => self.i += 1,
                            Some(b']') => {
                                self.i += 1;
                                return Ok(Value::Array(a));
                            }
                            _ => return self.err("expected ',' or ']'"),
                        }
                    }
                }
                Some(b'"') => {
                    // The string's extent, then serde_json for its escapes.
                    let start = self.i;
                    self.i += 1;
                    while self.i < self.s.len() && self.s[self.i] != b'"' {
                        self.i += if self.s[self.i] == b'\\' { 2 } else { 1 };
                    }
                    self.i += 1;
                    let raw = std::str::from_utf8(&self.s[start..self.i.min(self.s.len())]).map_err(|e| e.to_string())?;
                    serde_json::from_str(raw).map_err(|e| e.to_string())
                }
                Some(b't') if self.s[self.i..].starts_with(b"true") => {
                    self.i += 4;
                    Ok(Value::Bool(true))
                }
                Some(b'f') if self.s[self.i..].starts_with(b"false") => {
                    self.i += 5;
                    Ok(Value::Bool(false))
                }
                Some(b'n') if self.s[self.i..].starts_with(b"null") => {
                    self.i += 4;
                    Ok(Value::Null)
                }
                Some(c) if *c == b'-' || c.is_ascii_digit() => {
                    let start = self.i;
                    while self.i < self.s.len() && matches!(self.s[self.i], b'-' | b'+' | b'.' | b'e' | b'E' | b'0'..=b'9') {
                        self.i += 1;
                    }
                    let t = std::str::from_utf8(&self.s[start..self.i]).map_err(|e| e.to_string())?;
                    if let Ok(n) = t.parse::<i64>() {
                        return Ok(Value::from(n));
                    }
                    let f: f64 = t.parse().map_err(|_| format!("bad number {t}"))?;
                    Ok(serde_json::Number::from_f64(f).map(Value::Number).unwrap_or(Value::Null))
                }
                _ => self.err("unexpected input"),
            }
        }
    }
    let mut p = P { s: text.as_bytes(), i: 0 };
    let v = p.value()?;
    p.ws();
    if p.i != p.s.len() {
        return p.err("trailing input");
    }
    Ok(v)
}

/// Saved runs (runs.json).
pub fn read_runs(file: &std::path::Path) -> Result<Vec<Value>, String> {
    let text = std::fs::read_to_string(file).map_err(|e| format!("{}: {e}", file.display()))?;
    let v: Value = parse_json_exact(&text).map_err(|e| format!("{}: {e}", file.display()))?;
    match v {
        Value::Array(xs) => Ok(xs),
        _ => Err(format!("{}: not an array of runs", file.display())),
    }
}

const DENIAL_COLUMNS: [&str; 7] = ["condition", "seed", "block", "task", "attempt", "command", "error"];

fn denied(results: &[Value]) -> Vec<&Value> {
    results.iter().filter(|r| !arr(r, "sandboxDenials").is_empty()).collect()
}

fn table(cols: &[&str], rows: &[Row]) -> Vec<String> {
    let mut out = vec![format!("| {} |", cols.join(" | ")), format!("| {} |", cols.iter().map(|_| "---").collect::<Vec<_>>().join(" | "))];
    for r in rows {
        out.push(format!("| {} |", cols.iter().map(|c| cell(r, c)).collect::<Vec<_>>().join(" | ")));
    }
    out
}

const CONDITION_ORDER: [&str; 9] = ["none", "warn", "check", "warn+check", "warn+sync", "warn+uncommitted", "baseline", "ci", "leases"];

fn rank(c: &str) -> usize {
    if c == "none+ci" {
        CONDITION_ORDER.len() + 1
    } else {
        CONDITION_ORDER.iter().position(|x| *x == c).unwrap_or(CONDITION_ORDER.len())
    }
}

fn label(c: &str) -> String {
    match c {
        "warn" => "warn (primary)".into(),
        "none+ci" => "none+ci (a merge queue, for reference)".into(),
        other => other.into(),
    }
}

fn show_range(r: &Range, diff: bool) -> String {
    let Some(m) = r.median else { return "—".into() };
    let one = |x: Option<f64>| if diff { signed(x) } else { fmt(&num(x)) };
    format!("{} ({}–{})", one(Some(m)), one(r.min), one(r.max))
}

const SAFETY: [&str; 11] = ["condition", "rep", "correct", "broken", "brokenFixed", "brokenPassedVisible", "conflicts", "rejections", "givenUp", "probed", "wouldPass"];
const NOTES: [&str; 10] = [
    "condition",
    "tasks",
    "warnings",
    "affected-task warnings",
    "noise warnings",
    "warnings/task",
    "affected/task",
    "noise/task",
    "in context",
    "hook timeouts",
];

fn section(runs: &[Value]) -> Vec<String> {
    let mut rs: Vec<Value> = runs.to_vec();
    rs.sort_by_key(|r| rank(s(r, "condition"))); // stable, as Array.prototype.sort
    let summary = headline_summary(&rs);
    let diffs = headline_diffs(&rs);
    let aw = awareness_rows(&rs);
    let tw = task_waste_rows(&rs);
    let rf = sync_rows(&rs);
    let cr = caller_rows(&rs);
    let mut out: Vec<String> = Vec::new();
    fn push(out: &mut Vec<String>, xs: &[&str]) {
        out.extend(xs.iter().map(|x| x.to_string()));
    }
    if rs.first().is_some_and(is_long) {
        let long = mascc_stig_core::json::stringify(rs[0].get("long").filter(|l| !l.is_null()).unwrap_or(&json!({})));
        let kind = match s(&rs[0], "workload") {
            "text" => "Text workload (pages and settings)",
            "mixed" => "Mixed workload (Python modules, pages and settings)",
            _ => "Long workload",
        };
        out.push(format!("{kind}: {long}. Waste and early awareness are the primary outcomes."));
    } else {
        out.push("**Short workload: these one-shot tasks cannot show the value of avoiding wasted work through early awareness. Use `--workload long`; see bench/README.md, “Wasted work and time to awareness”.**".into());
    }
    out.push(String::new());
    out.push("### Wasted agent work and time to awareness".into());
    out.push(String::new());
    let mut cols: Vec<&str> = vec!["condition", "seeds"];
    cols.extend(HEADLINE_MEASURES);
    cols.push("all correct runs");
    let rows: Vec<Row> = summary
        .iter()
        .map(|sm| {
            let mut r = Row::new();
            r.insert("condition".into(), json!(label(&sm.condition)));
            r.insert("seeds".into(), json!(sm.seeds));
            for (k, v) in &sm.measures {
                r.insert(k.to_string(), json!(show_range(v, false)));
            }
            r.insert("all correct runs".into(), json!(format!("{}/{} measured ({} runs)", sm.completed, sm.completion_measured, sm.runs)));
            r
        })
        .collect();
    out.extend(table(&cols, &rows));
    out.push(String::new());
    out.push("Values are median (min–max) over seeds, after averaging repetitions within each seed. Awareness times are median (min–max) over individual disruptor-first pairs with a measured time; knownPairs and awarePairs show coverage. adaptedPairs counts successful adaptation probes before first integration; probedPairs is its measured denominator. Feature-first pairs and unmeasured times/probes are excluded, not counted as zero.".into());
    out.push(String::new());
    out.push("uncommittedReadsPerTask = `mascc diff --uncommitted` calls recorded per task; depsCommand / depsWarning = code that used a symbol its agent had seen in the peer's unlanded code, with `mascc diff --uncommitted` or in a warning that showed that code; peerWaitsCommand / peerWaitsWarning = landings that waited for that peer to land, by how the agent saw the code (a wait for both counts in both), and peerWaitS their median wait; warnedChanged / warnedDropped = dependent tasks warned that the peer changed the symbol again, or dropped its change (warn+uncommitted; — without mascc).".into());
    out.push(String::new());
    out.push("wastedSharePct = 100 × wastedUsd / total costUsd for each run, before averaging. untilAllCorrectS exists only when every task is correctly on main; all correct runs shows completed/measured runs. Costs include all agent runs, even for incomplete runs. Unknown values are —. Negative fromLandS means awareness before landing.".into());
    out.push(String::new());
    if !diffs.is_empty() {
        out.push("### Paired differences against none (mascc condition minus none)".into());
        out.push(String::new());
        let dk: Vec<String> = HEADLINE_MEASURES.iter().map(|k| format!("Δ{k}")).collect();
        let mut cols: Vec<&str> = vec!["condition", "paired seeds"];
        cols.extend(dk.iter().map(String::as_str));
        let rows: Vec<Row> = diffs
            .iter()
            .map(|d| {
                let mut r = Row::new();
                r.insert("condition".into(), json!(label(&d.condition)));
                r.insert("paired seeds".into(), json!(d.seeds));
                for (k, v) in &d.measures {
                    r.insert(format!("Δ{k}"), json!(show_range(v, true)));
                }
                r
            })
            .collect();
        out.extend(table(&cols, &rows));
        out.push(String::new());
        out.push("Differences are computed within each shared seed, then summarized as median (min–max); each measure omits unknown seed values. For awareness differences, first take each run’s median over measured disruptor-first pairs, then average repetitions. Smaller waste and awareness times are better; more adapted pairs are better. Waste-share differences are percentage points.".into());
        out.push(String::new());
    }
    push(&mut out, &["### Warnings delivered to affected tasks and other tasks (noise)", ""]);
    out.extend(table(&NOTES, &notes_summary(&rs)));
    out.push(String::new());
    let cost = cost_rows(&rs);
    if !cost.is_empty() {
        push(&mut out, &["### What warnings cost, and how they matched", ""]);
        out.extend(table(&COST_COLUMNS, &cost));
        out.push(String::new());
        out.push("*tokens/task* = tokens of the text the hooks printed for warnings (each warning's sentence, envelope and hunks, and each delivery's header), as mascc recorded it at delivery, per task; *tokens/warning* = the same per warning delivered; *sentence tokens/warning* = the warning sentence alone (what runs before 2026-11-26 could count). *in context* = as below. *lines*, *file*, *names*, *symbol* = warnings by how they matched the work (overlapping lines, the same file, a name, a parsed symbol); *other* = the work's own sync, checkpoint and landing notes. Runs with a mascc before 2026-11-26 recorded no delivered sizes: —.".into());
        out.push(String::new());
    }
    out.push("Count every entry in runs.json notes (the warnings delivered), including repeat deliveries. A warning is an affected-task warning when its recipient task is a feature in a known pair in that run’s pairs (either landing order); all other recipients count as noise. Divide each count by all tasks across these runs, including tasks with zero warnings. This is a recipient-based noise proxy, not a judgment of the warning text. If warnings or pairs were not recorded, that measurement is —.".into());
    out.push(String::new());
    out.push("*in context* = warnings whose text is in the model's input in the agent's transcript (--keep-transcripts), of those delivered; unknown ones (no transcript) are counted apart. *hook timeouts* = deliveries whose hook ran as long as its configured timeout: the agent dropped that output. See bench/README.md, “What Codex agents saw”.".into());
    out.push(String::new());
    out.push("### Backstop: integration safety".into());
    out.push(String::new());
    let safety: Vec<Row> = condition_rows(&rs)
        .into_iter()
        .map(|mut r| {
            let c = cell(&r, "condition");
            let of: Vec<&Value> = rs.iter().filter(|x| s(x, "condition") == c).collect();
            r.insert("probed".into(), num(Some(of.iter().map(|x| f(x, "rejectionsProbed").unwrap_or(0.0)).sum())));
            r.insert("wouldPass".into(), num(Some(of.iter().map(|x| f(x, "rejectionsThatWouldHavePassed").unwrap_or(0.0)).sum())));
            r
        })
        .collect();
    out.extend(table(&SAFETY, &safety));
    out.push(String::new());
    out.push("Safety counts are totals over all runs. probed = rejected candidates tested after the run; wouldPass = those whose merged candidate would have passed the oracle.".into());
    out.push(String::new());
    if !aw.0.is_empty() {
        out.push("### Time to awareness (known pairs: a disruptor changes the helper a feature task calls)".into());
        out.push(String::new());
        out.extend(table(&AWARE_CONDITION_COLUMNS, &aw.0));
        out.push(String::new());
        out.extend(table(&AWARE_PAIR_COLUMNS, &aw.1));
        out.push(String::new());
        if !aw.2.is_empty() {
            out.push("### After the warning: what the feature agent said next".into());
            out.push(String::new());
            out.push("For each known pair whose feature agent had a warning about the change: was it in the model's context, and the agent's next message or reasoning summary after it (from its transcript, at most 300 characters).".into());
            out.push(String::new());
            out.extend(aw.2.iter().cloned());
            out.push(String::new());
        }
    }
    if !cr.0.is_empty() {
        out.push("### Feature-first pairs: the disruptor and the feature's new calls (the second lander)".into());
        out.push(String::new());
        out.extend(table(&CALLERS_CONDITION_COLUMNS, &cr.0));
        out.push(String::new());
        if !cr.1.is_empty() {
            out.extend(table(&CALLERS_PAIR_COLUMNS, &cr.1));
            out.push(String::new());
        }
        out.push("A pair is *feature-first* when the feature lands before the disruptor: the disruptor's change can then break the feature's new calls on main. *toldBy*: how the disruptor first learned of those calls: *warning* (mascc warned it while both were unlanded), *landed* (mascc warned it when the feature landed), *sync* (mascc merged main into its workspace and listed the calls), *rejection* (the landing check stopped it: write_skew, outgoing), *oracle* (its landing broke main), *never*. *fromFeatureLandS*: seconds from the feature's landing (negative: before it). *adapted*: the disruptor's code at its first integration after the feature landed, merged onto main as it was then, passes the oracle and its goal. *broken…*: broken landings of a disruptor in a feature-first pair, of a feature in a disruptor-first pair, and of other tasks (— for runs saved before this was measured).".into());
        out.push(String::new());
    }
    if !rf.is_empty() {
        out.push("### Syncs by mascc (automation.sync)".into());
        out.push(String::new());
        out.extend(table(&SYNC_COLUMNS, &rf));
        out.push(String::new());
        out.push("*syncs* = times mascc merged main into a workspace itself (warn+sync); *skipped* = times it considered it and did not, counted once per work and main tip, by reason: *not_relevant* (nothing that landed concerns the work), *no_change* (the workspace already had main, e.g. the agent merged it), *not_clean* (the merge would conflict: the agent was told to merge itself), *in_progress_op* (a git operation or another tool call was running; which one in parentheses, e.g. *in_progress_op (another tool call is running)*, *in_progress_op (a merge is in progress)*), *budget* (not within the hook's time), *failed*. *adaptS* in the awareness tables = seconds from the disruptor's landing to the feature agent's first edit that calls the helper the new way.".into());
        out.push(String::new());
    }
    if !tw.is_empty() {
        push(&mut out, &["### Wasted work per task", ""]);
        out.extend(table(&TASK_WASTE_COLUMNS, &tw));
        out.push(String::new());
    }
    if !denied(&rs).is_empty() {
        out.push("### Git commands the sandbox denied".into());
        out.push(String::new());
        out.push("Git commands whose output in the agent's transcript has a sandbox error (\"Operation not permitted\", \"unable to lock\", \"denied locking\"). The agent could not merge or commit, so these runs measure the sandbox, not mascc.".into());
        out.push(String::new());
        let rows: Vec<Row> = rs
            .iter()
            .flat_map(|r| {
                arr(r, "sandboxDenials").iter().map(move |d| {
                    let mut x = Row::new();
                    put(&mut x, "condition", r.get("condition").cloned());
                    put(&mut x, "seed", r.get("seed").cloned());
                    x.insert("block".into(), null_if_undefined(r.get("block")));
                    put(&mut x, "task", d.get("task").cloned());
                    put(&mut x, "attempt", d.get("attempt").cloned());
                    let clean = |t: &str, chars: &[char]| t.chars().map(|c| if chars.contains(&c) { ' ' } else { c }).collect::<String>();
                    x.insert("command".into(), json!(format!("`{}`", clean(s(d, "command"), &['|', '`', '\n']))));
                    x.insert("error".into(), json!(clean(s(d, "error"), &['|', '\n'])));
                    x
                })
            })
            .collect();
        out.extend(table(&DENIAL_COLUMNS, &rows));
        out.push(String::new());
    }
    out.push("### Per run".into());
    out.push(String::new());
    let cols: Vec<&str> = COLUMNS.iter().chain(RUN_COLUMNS.iter()).copied().collect();
    out.extend(table(&cols, &run_rows(runs)));
    out.push(String::new());
    out
}

/// report.md: the meta lines, then each agent's (and setting's) tables.
pub fn to_markdown(results: &[Value], meta: &[(String, String)]) -> String {
    let flagged = denied(results);
    let mut out: Vec<String> = vec!["# mascc benchmark (live agents, Experiment B)".into(), String::new()];
    if !flagged.is_empty() {
        let which: Vec<String> = flagged
            .iter()
            .map(|r| {
                let block = match r.get("block") {
                    None => String::new(),
                    Some(b) => format!(" block {}", js_string(b)),
                };
                format!("{} seed {}{block}: {}", js_field(r, "condition"), js_field(r, "seed"), arr(r, "sandboxDenials").len())
            })
            .collect();
        out.push(format!(
            "**Warning: the agent's sandbox denied git commands in {} of {} runs ({}). These runs measure that failure, not mascc; see “Git commands the sandbox denied”.**",
            flagged.len(),
            results.len(),
            which.join("; ")
        ));
        out.push(String::new());
    }
    out.push(meta.iter().map(|(k, v)| format!("- **{k}**: {v}")).collect::<Vec<_>>().join("\n"));
    out.push(String::new());
    for (key, rows) in live_delay_rows(results) {
        out.push(format!("## {key}: value against delay"));
        out.push(String::new());
        out.extend(delay_markdown(&rows, false).into_iter().skip(2));
    }
    for (key, rows) in live_relevance_rows(results) {
        out.push(format!("## {key}: relevance"));
        out.push(String::new());
        out.extend(relevance_markdown(&rows, false).into_iter().skip(2));
    }
    for g in by_agent(results) {
        out.push(format!("## Agent {}, model {}, {}", g.agent, g.model, g.settings));
        out.push(String::new());
        out.extend(section(&g.results));
    }
    for l in FOOTER {
        out.push(l.to_string());
    }
    out.push(String::new());
    out.join("\n")
}

const FOOTER: [&str; 14] = [
    "Each agent and model has its own tables: Claude and Codex run with different limits (a dollar budget and a tool allowlist for Claude only), so they are not compared.",
    "Each workload setting has its own tables too: *tests N s* = each run of the visible suite (the agents', the merge queue's, the landing check's) takes about N s; *coverage f* = the visible suite tests a fraction f of the functions (the same ones in every condition for a seed).",
    "*none* / *none+ci* run without mascc (no hooks, no store): `git merge`, and for none+ci the tests on the merged result first (a merge queue).",
    "*correct* = landings after which the hidden oracle passes on main (every function's test, kept outside the agents' workspaces, without the sleep); *broken* = landings that broke it, reverted and redone (as after post-merge CI), *brokenFixed* of them later landed;",
    "*brokenPassedVisible* = broken landings that the visible suite (tests/, what the agents and the merge queue run) still passed: breaks it can't see;",
    "*conflicts* / *rejections* = textual conflicts / landing-check or merge-queue rejections, each recovered by a rebase and a repair turn, else a redo; *givenUp* = tasks dropped after max-recoveries;",
    "*makespanS* = seconds from the first agent start to the last correct landing; *landMedianS* / *landMaxS* = per landed task, from its first agent start to its landing;",
    "*agentS* = agent run time summed over all runs; tokens and *costUsd* as the selected agent reports them (Codex input includes cached input; unreported dollar cost is unknown); *correctPerHour* = correct per hour of makespan; *correctPerUsd* = correct per dollar.",
    "Backstop counts are summed over runs. Per-run efficiency rates use that run’s cost and makespan; headline values use the seed and pair summaries defined above.",
    "The primary comparison is warn against none, with the same seeds. none+ci is a merge queue, for reference; it is listed last. Each workload and long-workload size has separate tables.",
    "*wastedRuns*, *wastedS*, *wastedUsd*, *wastedInputTokens*, *wastedOutputTokens* = the agent runs whose attempt (a fresh workspace: the first one or a redo) never landed correctly, plus every repair turn, and their agent time, cost and tokens; *allCorrect* = at the end every task is correctly on main (the oracle passes; with the long workload, each task's change is there); *untilAllCorrectS* = then the makespan.",
    "*Time to awareness* (long workload): for each known pair, *order* = which of the two landed first (only *disruptor-first* pairs affect the feature); *toldBy* = how the feature task's agent first learned of the change: a mascc *warning* delivered to it about a file the disruptor changed, or, after the disruptor landed, a *rejection* by the landing check, a merge-*queue* failure, a textual *conflict*, or an *oracle* break of its landing; *fromWriteS* / *fromLandS* = seconds from the disruptor's first write of the helper (seen in its workspace) / from its landing (negative: before it landed); *warnedBefore* = a warning came before the feature's first integration attempt; *adapted* = the feature's code at its first integration attempt, merged onto main after the disruptor landed, passes the oracle and has the feature; *adaptS* = seconds from the disruptor's landing to the feature agent's first edit that calls the helper the new way (— if none, or without mascc's hooks); *mergedMain* = that code already contained the disruptor's landing (the agent brought main in); *exposedTime* / *exposedCalls* = share of the landed attempt's agent time / tool calls (mascc's hooks only) after the write and before the agent knew; *inContext* = one of the feature's warnings about the change is in the model's input in its transcript (— without a transcript or a warning).",
    "*seed*, *block*, *pos* = the run's seed, its block (one repetition of one seed: every condition once), and its position in the block. The order is counterbalanced across blocks. Rejection probes run after each run, off the clock.",
    "*sandboxDenials* = git commands that the agent's sandbox denied in the run (from the Codex transcripts; — without them). A run with any is flagged at the top of the report.",
];

/// How an agent first learned of a change, in the report's words (runs.json keeps 'note' for a mascc warning).
fn told_by(kind: &str) -> String {
    if kind == "note" {
        "warning".into()
    } else {
        kind.into()
    }
}

pub const AWARE_CONDITION_COLUMNS: [&str; 11] =
    ["condition", "pairs", "disruptorFirst", "toldBy", "fromWriteS", "fromLandS", "warnedBefore", "adapted", "adaptS", "exposedTime", "exposedCalls"];
pub const AWARE_PAIR_COLUMNS: [&str; 19] = [
    "condition",
    "seed",
    "block",
    "pair",
    "order",
    "writeS",
    "landS",
    "firstIntegrationS",
    "toldBy",
    "toldS",
    "fromWriteS",
    "fromLandS",
    "warnedBefore",
    "adapted",
    "adaptS",
    "mergedMain",
    "exposedTime",
    "exposedCalls",
    "inContext",
];
/// The sim's table of syncs by mascc (runs under warn+sync), as a report section; empty without one.
pub fn sync_markdown(results: &[Value]) -> String {
    let rows = sync_rows(results);
    if rows.is_empty() {
        return String::new();
    }
    let mut out = vec![String::new(), "### Syncs by mascc (automation.sync)".to_string(), String::new()];
    out.extend(table(&SYNC_COLUMNS, &rows));
    out.push(String::new());
    out.push("*syncs* = merges of main into a workspace that mascc made and recorded; *skipped* = syncs it judged and did not make, once per work and main tip, by reason (as in the live report).".into());
    out.push(String::new());
    out.join("\n")
}

pub const SYNC_COLUMNS: [&str; 5] = ["condition", "runs", "syncs", "skipped", "skippedBy"];
pub const TASK_WASTE_COLUMNS: [&str; 13] =
    ["condition", "seed", "block", "task", "kind", "runs", "wastedRuns", "agentS", "wastedS", "costUsd", "wastedUsd", "wastedInputTokens", "wastedOutputTokens"];
pub const CALLERS_CONDITION_COLUMNS: [&str; 8] = ["condition", "featureFirst", "toldBy", "fromFeatureLandS", "adapted", "brokenFeatureFirst", "brokenDisruptorFirst", "brokenOther"];
pub const CALLERS_PAIR_COLUMNS: [&str; 10] = ["condition", "seed", "block", "pair", "featureLandS", "disruptorLandS", "toldBy", "toldS", "fromFeatureLandS", "adapted"];

fn yes_no(v: Option<&Value>, null_when_undefined: bool) -> Value {
    match v {
        None if null_when_undefined => Value::Null,
        None => json!("no"),
        Some(Value::Null) => Value::Null,
        Some(x) => json!(if is_truthy(x) { "yes" } else { "no" }),
    }
}

fn pair_name(p: &Value) -> String {
    format!("t{} {} {} → t{}", js_field(p, "disruptor"), js_field(p, "change"), js_field(p, "helper"), js_field(p, "feature"))
}

fn block_of(r: &Value) -> Value {
    null_if_undefined(r.get("block"))
}

/// The awareness tables: per condition (medians over its pairs; counts), per pair, and the lines about what the
/// feature agent said after its warning.
pub fn awareness_rows(results: &[Value]) -> (Vec<Row>, Vec<Row>, Vec<String>) {
    let mut per_pair = Vec::new();
    let mut after = Vec::new();
    for r in results {
        for p in arr(r, "pairs") {
            let mut x = Row::new();
            put(&mut x, "condition", r.get("condition").cloned());
            put(&mut x, "seed", r.get("seed").cloned());
            x.insert("block".into(), block_of(r));
            x.insert("pair".into(), json!(pair_name(p)));
            put(&mut x, "order", p.get("order").cloned());
            x.insert("writeS".into(), secs_v(p.get("writeMs")));
            x.insert("landS".into(), secs_v(p.get("landMs")));
            x.insert("firstIntegrationS".into(), secs_v(p.get("firstIntegrationMs")));
            let aware = p.get("aware").filter(|a| !a.is_null());
            x.insert("toldBy".into(), json!(told_by(aware.and_then(|a| a.get("kind")).and_then(Value::as_str).unwrap_or("never"))));
            x.insert("toldS".into(), secs(aware.and_then(|a| f(a, "atMs"))));
            x.insert("fromWriteS".into(), secs_v(p.get("fromWriteMs")));
            x.insert("fromLandS".into(), secs_v(p.get("fromLandMs")));
            x.insert("warnedBefore".into(), json!(if truthy(p, "notedBeforeIntegration") { "yes" } else { "no" }));
            x.insert("adapted".into(), yes_no(p.get("adapted"), false));
            x.insert("adaptS".into(), secs(f(p, "adaptFromLandMs")));
            x.insert("mergedMain".into(), yes_no(p.get("broughtMainIn"), true));
            put(&mut x, "exposedTime", p.get("exposedShareTime").cloned());
            put(&mut x, "exposedCalls", p.get("exposedShareCalls").cloned());
            x.insert("inContext".into(), yes_no(p.get("warningInContext"), true));
            per_pair.push(x);
            // One line per pair with a measured warning: in context or not, and then what the agent said (quoted as text).
            if has(p, "warningInContext") {
                let block = if has(r, "block") { format!(", block {}", js_field(r, "block")) } else { String::new() };
                let adapted = match p.get("adapted") {
                    Some(Value::Null) => "—",
                    Some(v) if is_truthy(v) => "yes",
                    _ => "no",
                };
                let said = if !truthy(p, "warningInContext") {
                    "the warning was delivered but is not in the model's context.".to_string()
                } else if truthy(p, "afterWarning") {
                    format!("in context; next: `{}`", s(p, "afterWarning").replace('`', "'"))
                } else {
                    "in context; the agent said nothing after it.".to_string()
                };
                after.push(format!(
                    "- {}, seed {}{block}, {} ({}, adapted: {adapted}): {said}",
                    js_field(r, "condition"),
                    js_field(r, "seed"),
                    pair_name(p),
                    js_field(p, "order")
                ));
            }
        }
    }
    let mut by: Vec<(String, Vec<&Value>)> = Vec::new();
    for r in results {
        if arr(r, "pairs").is_empty() {
            continue;
        }
        let c = s(r, "condition").to_string();
        match by.iter_mut().find(|(k, _)| *k == c) {
            Some((_, ps)) => ps.extend(arr(r, "pairs").iter()),
            None => by.push((c, arr(r, "pairs").iter().collect())),
        }
    }
    let med = |xs: Vec<Option<f64>>| median(&xs.into_iter().flatten().collect::<Vec<_>>());
    let per_condition = by
        .into_iter()
        .map(|(condition, ps)| {
            let affected: Vec<&&Value> = ps.iter().filter(|p| s(p, "order") == "disruptor-first").collect();
            let kind_of = |p: &Value| p.get("aware").filter(|a| !a.is_null()).and_then(|a| a.get("kind")).and_then(Value::as_str).unwrap_or("never").to_string();
            let told: Vec<String> = ["note", "rejection", "queue", "conflict", "oracle", "never"]
                .iter()
                .map(|k| (k, affected.iter().filter(|p| kind_of(p) == *k).count()))
                .filter(|(_, n)| *n > 0)
                .map(|(k, n)| format!("{} {n}", told_by(k)))
                .collect();
            let probed: Vec<&&&Value> = affected.iter().filter(|p| p.get("adapted") != Some(&Value::Null)).collect();
            let mut x = Row::new();
            x.insert("condition".into(), json!(condition));
            x.insert("pairs".into(), json!(ps.len()));
            x.insert("disruptorFirst".into(), json!(affected.len()));
            x.insert("toldBy".into(), json!(if told.is_empty() { "—".into() } else { told.join(", ") }));
            x.insert("fromWriteS".into(), secs(med(affected.iter().map(|p| f(p, "fromWriteMs")).collect())));
            x.insert("fromLandS".into(), secs(med(affected.iter().map(|p| f(p, "fromLandMs")).collect())));
            x.insert("warnedBefore".into(), json!(affected.iter().filter(|p| truthy(p, "notedBeforeIntegration")).count()));
            x.insert(
                "adapted".into(),
                json!(if probed.is_empty() { "—".into() } else { format!("{}/{}", probed.iter().filter(|p| truthy(p, "adapted")).count(), probed.len()) }),
            );
            x.insert("adaptS".into(), secs(med(affected.iter().map(|p| f(p, "adaptFromLandMs")).collect())));
            x.insert("exposedTime".into(), num(med(affected.iter().map(|p| f(p, "exposedShareTime")).collect())));
            x.insert("exposedCalls".into(), num(med(affected.iter().map(|p| f(p, "exposedShareCalls")).collect())));
            x
        })
        .collect();
    (per_condition, per_pair, after)
}

/// Feature-first pairs (the second lander: the disruptor lands after the feature, so its change can break the
/// feature's new calls): how the disruptor learned of them, whether it had updated them before it integrated, and
/// broken landings by pair order. Empty when no run has pairs.
pub fn caller_rows(results: &[Value]) -> (Vec<Row>, Vec<Row>) {
    let ff = |r: &Value| -> Vec<Value> { arr(r, "pairs").iter().filter(|p| s(p, "order") == "feature-first").cloned().collect() };
    let mut per_pair = Vec::new();
    for r in results {
        for p in ff(r) {
            let f_land = match (f(&p, "callersToldMs"), f(&p, "callersFromFeatureLandMs")) {
                (Some(a), Some(b)) => Some(a - b),
                _ => None,
            };
            let mut x = Row::new();
            put(&mut x, "condition", r.get("condition").cloned());
            put(&mut x, "seed", r.get("seed").cloned());
            x.insert("block".into(), block_of(r));
            x.insert("pair".into(), json!(pair_name(&p)));
            x.insert("featureLandS".into(), secs(f_land));
            x.insert("disruptorLandS".into(), secs_v(p.get("landMs")));
            x.insert(
                "toldBy".into(),
                match p.get("callersToldBy") {
                    None => Value::Null,
                    Some(Value::Null) => json!("never"),
                    Some(v) => v.clone(),
                },
            );
            x.insert("toldS".into(), secs(f(&p, "callersToldMs")));
            x.insert("fromFeatureLandS".into(), secs(f(&p, "callersFromFeatureLandMs")));
            x.insert("adapted".into(), yes_no(p.get("disruptorAdapted"), true));
            per_pair.push(x);
        }
    }
    let mut by: Vec<(String, Vec<&Value>)> = Vec::new();
    for r in results {
        if arr(r, "pairs").is_empty() {
            continue;
        }
        let c = s(r, "condition").to_string();
        match by.iter_mut().find(|(k, _)| *k == c) {
            Some((_, rs)) => rs.push(r),
            None => by.push((c, vec![r])),
        }
    }
    let per_condition = by
        .into_iter()
        .map(|(condition, rs)| {
            let ps: Vec<Value> = rs.iter().flat_map(|r| ff(r)).collect();
            // Runs saved before this was measured have no callersToldBy: not counted as never.
            let told: Vec<String> = ["warning", "landed", "sync", "rejection", "oracle", "never"]
                .iter()
                .map(|k| {
                    let n = ps
                        .iter()
                        .filter(|p| match p.get("callersToldBy") {
                            None => false,
                            Some(Value::Null) => *k == "never",
                            Some(v) => v.as_str() == Some(k),
                        })
                        .count();
                    (k, n)
                })
                .filter(|(_, n)| *n > 0)
                .map(|(k, n)| format!("{k} {n}"))
                .collect();
            let probed: Vec<&Value> = ps.iter().filter(|p| has(p, "disruptorAdapted")).collect();
            let sum = |k: &str| -> Value {
                if rs.iter().all(|r| truthy(r, "brokenByOrder")) {
                    num(Some(rs.iter().map(|r| r.get("brokenByOrder").and_then(|b| f(b, k)).unwrap_or(0.0)).sum()))
                } else {
                    Value::Null
                }
            };
            let mut x = Row::new();
            x.insert("condition".into(), json!(condition));
            x.insert("featureFirst".into(), json!(ps.len()));
            x.insert("toldBy".into(), json!(if told.is_empty() { "—".into() } else { told.join(", ") }));
            x.insert("fromFeatureLandS".into(), secs(median(&ps.iter().filter_map(|p| f(p, "callersFromFeatureLandMs")).collect::<Vec<_>>())));
            x.insert(
                "adapted".into(),
                json!(if probed.is_empty() { "—".into() } else { format!("{}/{}", probed.iter().filter(|p| truthy(p, "disruptorAdapted")).count(), probed.len()) }),
            );
            x.insert("brokenFeatureFirst".into(), sum("featureFirst"));
            x.insert("brokenDisruptorFirst".into(), sum("disruptorFirst"));
            x.insert("brokenOther".into(), sum("other"));
            x
        })
        .collect();
    (per_condition, per_pair)
}

/// A skipped refresh's key in the report: its reason, and for in_progress_op what was in progress (`another tool call
/// is running`, `a merge is in progress`, ...), as mascc records it.
pub fn skip_key(reason: &str, detail: Option<&str>) -> String {
    match detail {
        Some(d) if reason == "in_progress_op" && !d.is_empty() => format!("{reason} ({})", d.strip_suffix(" in this workspace").unwrap_or(d)),
        _ => reason.to_string(),
    }
}

/// Refreshes per condition (runs with mascc's store only): by mascc, and skipped by reason. Empty when none was
/// measured.
pub fn sync_rows(results: &[Value]) -> Vec<Row> {
    let mut by: Vec<(String, Vec<&Value>)> = Vec::new();
    for r in results.iter().filter(|r| truthy(r, "sync")) {
        let c = s(r, "condition").to_string();
        match by.iter_mut().find(|(k, _)| *k == c) {
            Some((_, rs)) => rs.push(r),
            None => by.push((c, vec![r])),
        }
    }
    by.into_iter()
        .filter_map(|(condition, rs)| {
            let mut skipped: Vec<(String, f64)> = Vec::new();
            for r in &rs {
                for (k, n) in r["sync"].get("skipped").and_then(Value::as_object).into_iter().flatten() {
                    let n = n.as_f64().unwrap_or(0.0);
                    match skipped.iter_mut().find(|(x, _)| x == k) {
                        Some((_, m)) => *m += n,
                        None => skipped.push((k.clone(), n)),
                    }
                }
            }
            let syncs: f64 = rs.iter().map(|r| f(&r["sync"], "auto").unwrap_or(0.0)).sum();
            let total: f64 = skipped.iter().map(|(_, n)| n).sum();
            if syncs <= 0.0 && total <= 0.0 {
                return None;
            }
            let mut x = Row::new();
            x.insert("condition".into(), json!(condition));
            x.insert("runs".into(), json!(rs.len()));
            x.insert("syncs".into(), num(Some(syncs)));
            x.insert("skipped".into(), num(Some(total)));
            let by = skipped.iter().map(|(k, n)| format!("{k} {}", js_num(*n))).collect::<Vec<_>>().join(", ");
            x.insert("skippedBy".into(), json!(if by.is_empty() { "—".into() } else { by }));
            Some(x)
        })
        .collect()
}

/// A run of a workload with features and disruptors: `long`, `text` or `mixed`.
pub fn is_long(r: &Value) -> bool {
    matches!(s(r, "workload"), "long" | "text" | "mixed")
}

/// Wasted work per task, for the long workloads' runs.
pub fn task_waste_rows(results: &[Value]) -> Vec<Row> {
    let mut out = Vec::new();
    for r in results.iter().filter(|r| is_long(r) && truthy(r, "waste")) {
        let features = r.get("long").and_then(|l| f(l, "features")).unwrap_or(f64::INFINITY);
        for w in arr(&r["waste"], "perTask") {
            let mut x = Row::new();
            put(&mut x, "condition", r.get("condition").cloned());
            put(&mut x, "seed", r.get("seed").cloned());
            x.insert("block".into(), block_of(r));
            x.insert("task".into(), json!(format!("t{}", js_field(w, "task"))));
            x.insert("kind".into(), json!(if f(w, "task").unwrap_or(0.0) >= features { "disruptor" } else { "feature" }));
            put(&mut x, "runs", w.get("runs").cloned());
            put(&mut x, "wastedRuns", w.get("wastedRuns").cloned());
            x.insert("agentS".into(), secs_v(w.get("agentMs")));
            x.insert("wastedS".into(), secs_v(w.get("wastedMs")));
            put(&mut x, "costUsd", w.get("costUsd").cloned());
            put(&mut x, "wastedUsd", w.get("wastedCostUsd").cloned());
            put(&mut x, "wastedInputTokens", w.get("wastedInputTokens").cloned());
            put(&mut x, "wastedOutputTokens", w.get("wastedOutputTokens").cloned());
            out.push(x);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn to_fixed_as_javascript_rounds() {
        assert_eq!(fixed(0.125, 2), "0.13");
        assert_eq!(fixed(0.375, 2), "0.38");
        assert_eq!(fixed(1.005, 2), "1.00"); // 1.00499999999999989…
        assert_eq!(fixed(2.5, 0), "3");
        assert_eq!(fixed(-2.5, 0), "-3");
        assert_eq!(fixed(-0.001, 2), "-0.00");
        assert_eq!(fixed(9.999, 2), "10.00");
        assert_eq!(fixed(123.456, 1), "123.5");
        assert_eq!(fixed(0.0, 2), "0.00");
        assert_eq!(fixed(5.25, 3), "5.250");
        assert_eq!(fmt(&json!(5.25)), "5.25");
        assert_eq!(fmt(&json!(3)), "3");
        assert_eq!(fmt(&json!(3.0)), "3");
        assert_eq!(fmt(&Value::Null), "—");
    }

    #[test]
    fn json_numbers_are_read_exactly() {
        let v = parse_json_exact(r#"{"a": [0.12030129999999999, 0.059172499999999996, 1, -2.5e3, "x\"y", true, null], "b": {}}"#).unwrap();
        assert_eq!(mascc_stig_core::json::stringify(&v), r#"{"a":[0.12030129999999999,0.059172499999999996,1,-2500,"x\"y",true,null],"b":{}}"#);
        assert!(parse_json_exact("[1,]").is_err() && parse_json_exact("{} x").is_err());
    }

    /// A run as runs.json has it, for the "value against delay" table.
    fn run(condition: &str, delay: Option<f64>, from_write_ms: f64, adapted: bool, all_correct: bool) -> Value {
        let mut r = json!({
            "agent": "claude", "model": "haiku", "condition": condition, "seed": 1, "rejections": 1, "broken": 0,
            "rejectionsThatWouldHavePassed": 1, "rejectionsProbed": 1,
            "pairs": [{"order": "disruptor-first", "fromWriteMs": from_write_ms, "aware": {"kind": "note"}, "adapted": adapted}],
            "metrics": {"wastedRuns": 2, "wastedMs": 30000, "allCorrect": all_correct, "untilAllCorrectMs": 600000},
        });
        if let Some(d) = delay {
            r["delayS"] = json!(d);
        }
        r
    }

    #[test]
    fn value_against_delay_one_row_per_condition_and_delay_only_with_delays() {
        assert!(live_delay_rows(&[run("warn+check", None, 1000.0, true, true)]).is_empty());
        assert!(live_delay_rows(&[run("warn+check", Some(0.0), 1000.0, true, true)]).is_empty());
        let runs = vec![
            run("warn+sync", Some(5.0), 9000.0, false, false),
            run("warn+check", Some(5.0), 8000.0, false, true),
            run("warn+check", Some(0.0), 2000.0, true, true),
            run("warn+check", Some(0.0), 4000.0, true, true),
        ];
        let groups = live_delay_rows(&runs);
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].0, "Agent claude, model haiku, tests 0 s, coverage 1");
        let rows = &groups[0].1;
        let cell = |i: usize, c: &str| fmt(&rows[i][c]);
        let order: Vec<(String, String)> = (0..rows.len()).map(|i| (cell(i, "condition"), cell(i, "delayS"))).collect();
        assert_eq!(order, [("warn+check", "0"), ("warn+check", "5"), ("warn+sync", "5")].map(|(a, b)| (a.to_string(), b.to_string())));
        assert_eq!(cell(0, "runs"), "2");
        assert_eq!(cell(0, "awarenessS"), "3 (2–4)");
        assert_eq!(cell(0, "adaptedBeforeIntegrating"), "2/2");
        assert_eq!(cell(1, "adaptedBeforeIntegrating"), "0/1");
        assert_eq!(cell(0, "wastedS"), "30");
        assert_eq!(cell(0, "wouldPass"), "2/2");
        assert_eq!(cell(2, "untilAllCorrectS"), "— (0/1 runs)");
        assert_eq!(cell(0, "untilAllCorrectS"), "600.0 (2/2 runs)");
        // The settings name the delay (each delay is its own set of tables), and the CSV has its column.
        assert_eq!(settings_of(&runs[0]), "tests 0 s, coverage 1, news delay 5 s");
        assert_eq!(settings_of(&runs[2]), "tests 0 s, coverage 1");
        assert!(to_csv(&runs).lines().next().unwrap().ends_with(",delayS"));
        assert!(!to_csv(&[run("warn", None, 1.0, true, true)]).contains("delayS"));
        assert!(to_markdown(&runs, &[]).contains("value against delay"));
    }

    #[test]
    fn claude_allowlist_versions_get_their_own_tables() {
        let mut old = json!({"agent": "claude", "model": "haiku", "condition": "check", "seed": 1, "testSeconds": 0, "coverage": 1});
        let mut new = old.clone();
        new["allowlistVersion"] = json!(2);
        assert_eq!(settings_of(&old), "tests 0 s, coverage 1");
        assert_eq!(settings_of(&new), "tests 0 s, coverage 1, allowlist v2");
        old["allowlistVersion"] = json!(1);
        assert_eq!(settings_of(&old), "tests 0 s, coverage 1");
        let groups = by_agent(&[old, new.clone()]);
        assert_eq!(groups.len(), 2);
        let mut codex = new;
        codex["agent"] = json!("codex");
        assert_eq!(settings_of(&codex), "tests 0 s, coverage 1");
    }

    #[test]
    fn utf16_slices() {
        assert_eq!(js_len("a…b"), 3);
        assert_eq!(js_slice("a😀b", 0, 3), "a😀");
        assert_eq!(js_slice("a😀b", 0, 2), "a");
        assert_eq!(js_slice_end("hello", 3), "llo");
        assert_eq!(js_slice_end("hi", 3), "hi");
    }
}

#[cfg(test)]
mod recorded {
    //! live-report.test.ts: the reports over recorded runs, kept as fixtures (crates/bench/fixtures).
    use super::*;
    use std::path::PathBuf;

    fn results_dir(name: &str) -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fixtures").join(name)
    }
    fn recorded(name: &str) -> Vec<Value> {
        read_runs(&results_dir(name).join("runs.json")).unwrap()
    }
    fn near(a: Option<f64>, b: f64) {
        assert!(a.is_some_and(|a| (a - b).abs() < 1e-9), "{a:?} != {b}");
    }
    fn rng(n: usize, med: f64, min: f64, max: f64) -> Range {
        Range { n, median: Some(med), min: Some(min), max: Some(max) }
    }

    // TS: 'recorded long-check: waste share, pair medians/ranges, adaptation and warnings noise'
    #[test]
    #[allow(clippy::approx_constant)] // 0.318 s is a recorded time, not 1/π
    fn recorded_long_check() {
        let rs = recorded("long-check");
        let rows = headline_summary(&rs);
        let none = rows.iter().find(|r| r.condition == "none").unwrap();
        let warn = rows.iter().find(|r| r.condition == "warn").unwrap();
        assert_eq!(none.measure("wastedRuns"), rng(1, 2.0, 2.0, 2.0));
        assert_eq!(none.measure("wastedS").median, Some(56.596));
        near(none.measure("wastedUsd").median, 0.1092663);
        near(none.measure("wastedSharePct").median, 100.0 * 0.1092663 / 0.3368273);
        assert_eq!(none.measure("fromWriteS"), rng(2, (10.549 + 21.266) / 2.0, 10.549, 21.266));
        near(none.measure("fromLandS").median, 7.753);
        assert_eq!(warn.measure("fromWriteS"), rng(2, 0.318, 0.002, 0.634));
        assert_eq!(warn.measure("fromLandS"), rng(2, -12.564, -12.893, -12.235));
        assert_eq!((warn.measure("adaptedPairs").median, warn.measure("probedPairs").median, warn.completed), (Some(2.0), Some(2.0), 1));
        assert_eq!(warn.measure("untilAllCorrectS").median, Some(64.026));
        assert_eq!(warn.measure("warningsDelivered").median, Some(21.0));
        let w = rs.iter().find(|r| s(r, "condition") == "warn").unwrap();
        assert_eq!(note_counts(w), Some(NoteCounts { delivered: 21, affected: Some(11), noise: Some(10) }));
        assert_eq!(
            Value::Array(notes_summary(&rs).into_iter().map(Value::Object).collect()),
            json!([{"condition": "warn", "tasks": 4, "warnings": 21, "affected-task warnings": 11, "noise warnings": 10, "warnings/task": 5.25,
                    "affected/task": 2.75, "noise/task": 2.5, "in context": null, "hook timeouts": null}])
        );
        let d = &headline_diffs(&rs)[0];
        assert_eq!((d.condition.as_str(), d.seeds), ("warn", 1));
        assert_eq!(d.measure("wastedRuns").median, Some(-2.0));
        near(d.measure("wastedS").median, -56.596);
        near(d.measure("wastedUsd").median, -0.1092663);
        near(d.measure("fromWriteS").median, -15.5895);
        near(d.measure("fromLandS").median, -20.317);
        near(d.measure("costUsd").median, 0.1634428);
        near(d.measure("untilAllCorrectS").median, 0.785);
        assert_eq!(d.measure("adaptedPairs").median, Some(2.0));
        assert_eq!(d.measure("warningsDelivered").median, Some(21.0));
    }

    // TS: 'seed pairing averages repetitions, uses per-run shares, and subtracts before taking medians'
    #[test]
    fn seed_pairing_averages_repetitions() {
        let template = recorded("long-check")[0].clone();
        let make = |condition: &str, seed: i64, cost: Option<f64>, waste: f64| {
            let mut r = template.clone();
            r["condition"] = json!(condition);
            r["seed"] = json!(seed);
            r["metrics"]["costUsd"] = num(cost);
            r["metrics"]["wastedCostUsd"] = json!(waste);
            r
        };
        let mut rs = vec![
            make("none", 1, Some(1.0), 1.0),
            make("none", 1, Some(3.0), 0.0),
            make("none", 2, Some(2.0), 0.5),
            make("warn", 1, Some(2.0), 0.2),
            make("warn", 1, Some(4.0), 0.4),
            make("warn", 2, Some(1.0), 0.3),
        ];
        let close = |a: Range, b: Range| {
            assert_eq!(a.n, b.n);
            for (x, y) in [(a.median, b.median), (a.min, b.min), (a.max, b.max)] {
                assert!((x.unwrap() - y.unwrap()).abs() < 1e-9, "{a:?} != {b:?}");
            }
        };
        close(headline_summary(&rs)[0].measure("wastedSharePct"), rng(2, 37.5, 25.0, 50.0));
        let sp = headline_diffs(&rs)[0].measure("wastedSharePct");
        close(sp, rng(2, -17.5, -40.0, 5.0));
        rs.push(make("warn", 99, Some(100.0), 100.0));
        close(headline_diffs(&rs)[0].measure("wastedSharePct"), sp);
        rs[3]["metrics"]["costUsd"] = Value::Null;
        close(headline_diffs(&rs)[0].measure("wastedSharePct"), rng(1, 5.0, 5.0, 5.0));
    }

    // TS: 'awareness pools measured pairs; feature-first and missing values are excluded without inventing zeroes'
    #[test]
    fn awareness_pools_measured_pairs() {
        let mut r = recorded("long-check")[0].clone();
        let p = r["pairs"][0].clone();
        let with = |k: &[(&str, Value)]| {
            let mut q = p.clone();
            for (key, v) in k {
                q[*key] = v.clone();
            }
            q
        };
        let mut pairs: Vec<Value> = [1, 3, 9].iter().map(|s| with(&[("fromWriteMs", json!(s * 1000))])).collect();
        pairs.push(with(&[("order", json!("feature-first")), ("fromWriteMs", json!(999_000))]));
        pairs.push(with(&[("fromWriteMs", Value::Null), ("fromLandMs", Value::Null), ("aware", Value::Null), ("adapted", Value::Null)]));
        r["pairs"] = json!(pairs);
        let mut other = r.clone();
        other["seed"] = json!(2);
        other["pairs"] = json!([with(&[("fromWriteMs", json!(11_000))])]);
        let m = &headline_summary(&[r.clone(), other])[0];
        assert_eq!(m.measure("fromWriteS"), rng(4, 6.0, 1.0, 11.0));
        assert_eq!(headline_value(&r, "knownPairs"), Some(4.0));
        assert_eq!(headline_value(&r, "awarePairs"), Some(3.0));
        assert_eq!(headline_value(&r, "probedPairs"), Some(3.0));
        r["metrics"]["allCorrect"] = json!(false);
        assert_eq!(headline_value(&r, "untilAllCorrectS"), None);
        r["metrics"]["costUsd"] = Value::Null;
        assert_eq!(headline_value(&r, "wastedSharePct"), None);
        r["metrics"]["costUsd"] = json!(0);
        assert_eq!(headline_value(&r, "wastedSharePct"), None);
        r.as_object_mut().unwrap().remove("pairs");
        assert_eq!(note_counts(&r).unwrap().affected, None);
        r.as_object_mut().unwrap().remove("notes");
        assert_eq!(note_counts(&r), None);
    }

    // TS: 'layout: primary warn vs none, queue last, safety as backstop; long and short groups remain separate'
    /// What warnings cost: the text the hooks printed when mascc recorded it, else the sentences; by how they matched.
    #[test]
    fn warning_cost_counts_what_the_hooks_printed() {
        let note = |m: &str, d: Option<(i64, i64, i64, i64)>, matched: &str| match d {
            Some((c, t, dc, dt)) => json!({"message": m, "deliveredChars": c, "deliveredTokens": t, "deliveryChars": dc, "deliveryTokens": dt, "matched": matched}),
            None => json!({"message": m, "deliveredChars": null, "deliveredTokens": null, "deliveryChars": null, "deliveryTokens": null, "matched": null}),
        };
        let new = vec![note("abcd", Some((100, 25, 160, 40)), "lines"), json!({"message": "efgh", "deliveredChars": 80, "deliveredTokens": 20, "matched": "names"})];
        assert_eq!(delivered_chars(&new), 160.0, "the deliveries' whole texts");
        assert_eq!(delivered_chars(&[note("abcd", None, ""), note("ef", None, "")]), 6.0, "before: the sentences");
        let runs = vec![json!({"condition": "warn", "tasks": 2, "notes": new}), json!({"condition": "warn+check", "tasks": 2, "notes": [note("abcdefgh", None, "")]})];
        let rows = cost_rows(&runs);
        assert_eq!(rows.len(), 2);
        let r = &rows[0];
        assert_eq!((r["warnings"].clone(), r["tokens/task"].clone(), r["tokens/warning"].clone()), (json!(2), json!(20), json!(20)));
        assert_eq!((r["lines"].clone(), r["names"].clone(), r["symbol"].clone(), r["other"].clone()), (json!(1), json!(1), json!(0), json!(0)));
        assert_eq!((rows[1]["tokens/task"].clone(), rows[1]["sentence tokens/warning"].clone(), rows[1]["lines"].clone()), (Value::Null, json!(2), Value::Null));
    }

    #[test]
    fn layout() {
        let rs = recorded("long-check");
        let mut queue = rs[0].clone();
        queue["condition"] = json!("none+ci");
        let mut all = vec![queue];
        all.extend(rs.clone());
        let md = to_markdown(&all, &[]);
        let headline = md.split("### Wasted agent work and time to awareness").nth(1).unwrap().split("### Paired differences").next().unwrap();
        assert!(headline.find("| none |").unwrap() < headline.find("| warn (primary) |").unwrap());
        assert!(headline.find("| warn (primary) |").unwrap() < headline.find("| none+ci (a merge queue, for reference) |").unwrap());
        assert!(md.find("### Paired differences against none").unwrap() < md.find("### Backstop: integration safety").unwrap());
        assert!(md.find("### Warnings delivered").unwrap() < md.find("### Backstop: integration safety").unwrap());
        let diffs = md.split("### Paired differences").nth(1).unwrap().split("### Warnings delivered").next().unwrap();
        assert!(!diffs.contains("none+ci"));
        let short = recorded("live-controls-check");
        assert!(regex::Regex::new(r"Short workload:.*cannot show.*wasted work.*--workload long").unwrap().is_match(&to_markdown(&short, &[])));
        let mut clone = rs[0].clone();
        clone["long"]["featureModules"] = json!(clone["long"]["featureModules"].as_f64().unwrap() + 1.0);
        let mut default = rs[0].clone();
        default["workload"] = json!("default");
        default.as_object_mut().unwrap().remove("long");
        let mut groups = rs.clone();
        groups.push(default);
        groups.push(clone);
        assert_eq!(by_agent(&groups).len(), 3);
    }

    // A recorded run: its conditions as saved, and the report's rows for them.
    #[test]
    fn saved_runs_read_with_their_condition_names() {
        let file = results_dir("long-claude").join("runs.json");
        let runs = read_runs(&file).unwrap();
        let mut names: Vec<String> = distinct(runs.iter().map(|r| s(r, "condition").to_string()));
        names.sort();
        assert_eq!(names, ["check", "none", "none+ci", "warn", "warn+check"]);
        let md = to_markdown(&runs, &[]);
        for c in ["warn (primary)", "check", "warn+check"] {
            assert!(md.contains(&format!("| {c} |")));
        }
    }

    // TS: 'recorded Codex luna run: the sandbox denied `git merge` twice; runs.json gets sandboxDenials and the report flags the run'
    #[test]
    fn recorded_codex_luna_sandbox_denials() {
        let dir = results_dir("codex-luna-transcripts");
        let rs = with_denials(read_runs(&dir.join("runs.json")).unwrap(), &dir);
        let d = arr(&rs[0], "sandboxDenials");
        let got: Vec<(Value, Value, Value)> = d.iter().map(|x| (x["task"].clone(), x["attempt"].clone(), x["command"].clone())).collect();
        assert_eq!(got, [(json!(0), json!(0), json!("git merge --autostash main")), (json!(2), json!(0), json!("git merge --autostash main"))]);
        assert!(d.iter().all(|x| s(x, "error").contains("ORIG_HEAD.lock': Operation not permitted")));
        let md = to_markdown(&rs, &[]);
        assert!(regex::Regex::new(r"^# mascc benchmark.*\n\n\*\*Warning: the agent's sandbox denied git commands in 1 of 1 runs \(warn seed 1 block 1: 2\)").unwrap().is_match(&md));
        assert!(regex::Regex::new(r"(?s)### Git commands the sandbox denied\n.*\| warn \| 1 \| 1 \| 2 \| 0 \| `git merge --autostash main` \| fatal: update_ref failed").unwrap().is_match(&md));
        assert!(!to_markdown(&recorded("long-check"), &[]).contains("### Git commands the sandbox denied"));
        let run = json!({"agent": "codex", "task": 0, "attempt": 0, "kind": "initial", "transcript": null});
        assert_eq!(run_denials(&[run], &|_| None), None, "no transcript: no measure");
    }
}
