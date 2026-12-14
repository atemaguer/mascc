//! Wasted work and time to awareness, for the live benchmark. Pure functions over what a run recorded.
//!
//! Wasted work. An attempt is one line of work in a fresh workspace: the initial run or a redo, with the repair turns
//! made in place on it. An agent run is wasted if its attempt never landed correctly (it was discarded for a redo, it
//! broke main and was reverted, it was given up, or its agent failed), and every repair turn is wasted (it only redoes
//! part of the work because of a conflicting change). The initial run of an attempt that was repaired and then landed
//! is not wasted: its work is on main.
//!
//! Time to awareness, for each known pair (a disruptor that changes a helper, a feature task that calls it): from the
//! disruptor's first write of the helper, and from its correct landing, to the first moment the feature task was told:
//! `note` (a mascc note delivered to the feature's agent about a file the disruptor changed, after the disruptor's
//! write), `rejection` (mascc's landing check rejected the feature's landing), `queue` (the merge queue did), `conflict`
//! (a textual conflict), `oracle` (the feature's landing broke main). Integration events count only after the
//! disruptor landed. Without mascc there are no notes: the harness knows only the integration events.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::live_agent::{AgentRun, RunKind};

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WasteTotals {
    pub runs: u64,
    pub wasted_runs: u64,
    pub agent_ms: f64,
    pub wasted_ms: f64,
    /// None if any agent run's cost is unknown (Codex).
    pub cost_usd: Option<f64>,
    pub wasted_cost_usd: Option<f64>,
    pub wasted_input_tokens: f64,
    pub wasted_output_tokens: f64,
    pub wasted_cache_read_tokens: f64,
    pub wasted_cache_creation_tokens: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TaskWaste {
    pub task: i64,
    #[serde(flatten)]
    pub totals: WasteTotals,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WasteSummary {
    pub per_task: Vec<TaskWaste>,
    pub total: WasteTotals,
}

/// Is the agent run wasted, given the attempt lines (task, line) that landed correctly?
pub fn is_wasted(a: &AgentRun, landed: &BTreeSet<(i64, i64)>) -> bool {
    a.kind == RunKind::Repair || !landed.contains(&(a.task, a.line.unwrap_or(0)))
}

fn totals(runs: &[&AgentRun], landed: &BTreeSet<(i64, i64)>) -> WasteTotals {
    let w: Vec<&AgentRun> = runs.iter().copied().filter(|a| is_wasted(a, landed)).collect();
    let sum = |xs: &[&AgentRun], f: &dyn Fn(&AgentRun) -> f64| xs.iter().map(|a| f(a)).sum::<f64>();
    let unknown = runs.iter().any(|a| a.cost_usd.is_none());
    let cost = |xs: &[&AgentRun]| if xs.iter().any(|a| a.cost_usd.is_none()) { None } else { Some(sum(xs, &|a| a.cost_usd.unwrap_or(0.0))) };
    WasteTotals {
        runs: runs.len() as u64,
        wasted_runs: w.len() as u64,
        agent_ms: sum(runs, &|a| a.ms),
        wasted_ms: sum(&w, &|a| a.ms),
        cost_usd: cost(runs),
        wasted_cost_usd: if unknown { None } else { cost(&w) },
        wasted_input_tokens: sum(&w, &|a| a.input_tokens),
        wasted_output_tokens: sum(&w, &|a| a.output_tokens),
        wasted_cache_read_tokens: sum(&w, &|a| a.cache_read_tokens),
        wasted_cache_creation_tokens: sum(&w, &|a| a.cache_creation_tokens),
    }
}

/// Wasted work per task and in total. `landed`: the correct landings, as (task, attempt line).
pub fn wasted_work(runs: &[AgentRun], landed: &[(i64, Option<i64>)]) -> WasteSummary {
    let set: BTreeSet<(i64, i64)> = landed.iter().map(|(t, l)| (*t, l.unwrap_or(0))).collect();
    let tasks: BTreeSet<i64> = runs.iter().map(|a| a.task).collect();
    let all: Vec<&AgentRun> = runs.iter().collect();
    WasteSummary {
        per_task: tasks
            .into_iter()
            .map(|task| {
                let of: Vec<&AgentRun> = runs.iter().filter(|a| a.task == task).collect();
                TaskWaste { task, totals: totals(&of, &set) }
            })
            .collect(),
        total: totals(&all, &set),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AwarenessKind {
    Note,
    Rejection,
    Queue,
    Conflict,
    Oracle,
}

pub const AWARENESS_KINDS: [AwarenessKind; 5] = [AwarenessKind::Note, AwarenessKind::Rejection, AwarenessKind::Queue, AwarenessKind::Conflict, AwarenessKind::Oracle];

impl AwarenessKind {
    pub fn as_str(self) -> &'static str {
        match self {
            AwarenessKind::Note => "note",
            AwarenessKind::Rejection => "rejection",
            AwarenessKind::Queue => "queue",
            AwarenessKind::Conflict => "conflict",
            AwarenessKind::Oracle => "oracle",
        }
    }
}

/// Something that told a task's agent about a change: a delivered note (with its file) or an integration failure.
#[derive(Debug, Clone, PartialEq)]
pub struct AwarenessEvent {
    pub task: i64,
    pub kind: AwarenessKind,
    pub at_ms: f64,
    pub path: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct PairTimes {
    /// The disruptor's first write of the helper, and its first correct landing (ms since the run's first agent start).
    pub write_ms: Option<f64>,
    pub land_ms: Option<f64>,
    /// The feature's first integration attempt and its correct landing.
    pub first_integration_ms: Option<f64>,
    pub feature_land_ms: Option<f64>,
    /// The files the disruptor's landing changed: a note about one of them is about the disruptor's change.
    pub paths: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Order {
    #[serde(rename = "disruptor-first")]
    DisruptorFirst,
    #[serde(rename = "feature-first")]
    FeatureFirst,
}

impl Order {
    pub fn as_str(self) -> &'static str {
        match self {
            Order::DisruptorFirst => "disruptor-first",
            Order::FeatureFirst => "feature-first",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Aware {
    pub kind: AwarenessKind,
    pub at_ms: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Awareness {
    /// disruptor-first: the disruptor landed before the feature (the feature is the one affected); feature-first: the
    /// other way.
    pub order: Order,
    pub aware: Option<Aware>,
    pub from_write_ms: Option<f64>,
    /// Negative: the feature learned of the change before it landed (a note about the uncommitted write).
    pub from_land_ms: Option<f64>,
    /// A note about the change was delivered before the feature's first integration attempt.
    pub noted_before_integration: bool,
}

/// When did the feature learn of the disruptor's change, and how?
pub fn pair_awareness(feature: i64, t: &PairTimes, events: &[AwarenessEvent]) -> Awareness {
    let order = match (t.feature_land_ms, t.land_ms) {
        (Some(f), None) => Some(f),
        (Some(f), Some(l)) if f < l => Some(f),
        _ => None,
    }
    .map_or(Order::DisruptorFirst, |_| Order::FeatureFirst);
    let relevant: Vec<&AwarenessEvent> = events
        .iter()
        .filter(|e| {
            e.task == feature
                && if e.kind == AwarenessKind::Note {
                    t.write_ms.is_some_and(|w| e.at_ms >= w) && (t.paths.is_empty() || e.path.as_ref().is_some_and(|p| t.paths.contains(p)))
                } else {
                    t.land_ms.is_some_and(|l| e.at_ms >= l)
                }
        })
        .collect();
    let first = relevant.iter().fold(None::<&&AwarenessEvent>, |a, e| match a {
        Some(a) if e.at_ms >= a.at_ms => Some(a),
        _ => Some(e),
    });
    let aware = first.map(|e| Aware { kind: e.kind, at_ms: e.at_ms });
    Awareness {
        order,
        aware,
        from_write_ms: aware.and_then(|a| t.write_ms.map(|w| a.at_ms - w)),
        from_land_ms: aware.and_then(|a| t.land_ms.map(|l| a.at_ms - l)),
        noted_before_integration: relevant
            .iter()
            .any(|e| e.kind == AwarenessKind::Note && t.first_integration_ms.is_none_or(|f| e.at_ms < f)),
    }
}

/// The share of the landed attempt's work done after the disruptor's write and before the agent knew: by agent time
/// (the overlap of the attempt's agent runs with that window, over their total), and by tool calls when mascc's hooks
/// recorded them (calls in the window over all the attempt's calls). None if there is no window (no write, or never
/// told).
pub fn exposure(intervals: &[(f64, f64)], calls: Option<&[f64]>, from_ms: Option<f64>, to_ms: Option<f64>) -> (Option<f64>, Option<f64>) {
    let (Some(from), Some(to)) = (from_ms, to_ms) else { return (None, None) };
    let total: f64 = intervals.iter().map(|(a, b)| (b - a).max(0.0)).sum();
    let inside: f64 = intervals.iter().map(|(a, b)| (b.min(to) - a.max(from)).max(0.0)).sum();
    let calls = calls.filter(|c| !c.is_empty()).map(|c| c.iter().filter(|x| **x >= from && **x < to).count() as f64 / c.len() as f64);
    (if total > 0.0 { Some(inside / total) } else { None }, calls)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(task: i64, kind: RunKind, line: i64, at_ms: f64, ms: f64, cost: Option<f64>) -> AgentRun {
        AgentRun {
            task,
            kind,
            line: Some(line),
            at_ms: Some(at_ms),
            ms,
            cost_usd: cost,
            input_tokens: 10.0,
            output_tokens: 1.0,
            ..AgentRun::default()
        }
    }

    // TS (long.test.ts): 'wasted work: runs of attempts that never landed, and every repair turn'
    #[test]
    fn wasted_work_runs_of_attempts_that_never_landed_and_every_repair_turn() {
        let runs = vec![
            run(0, RunKind::Initial, 0, 0.0, 100.0, Some(1.0)), // landed after a repair: not wasted
            run(0, RunKind::Repair, 0, 150.0, 20.0, Some(0.25)), // a repair: wasted
            run(1, RunKind::Initial, 0, 0.0, 80.0, Some(0.5)),  // broke main, redone: wasted
            run(1, RunKind::Redo, 1, 120.0, 60.0, Some(0.5)),   // landed
            run(2, RunKind::Initial, 0, 0.0, 30.0, Some(0.1)),  // given up: wasted
        ];
        let w = wasted_work(&runs, &[(0, Some(0)), (1, Some(1))]);
        assert_eq!(w.total.runs, 5);
        assert_eq!(w.total.wasted_runs, 3);
        assert_eq!(w.total.wasted_ms, 130.0);
        assert_eq!(w.total.wasted_cost_usd, Some(0.85));
        assert_eq!(w.total.wasted_input_tokens, 30.0);
        let per: Vec<(i64, u64, f64)> = w.per_task.iter().map(|t| (t.task, t.totals.wasted_runs, t.totals.wasted_ms)).collect();
        assert_eq!(per, [(0, 1, 20.0), (1, 1, 80.0), (2, 1, 30.0)]);
        let mut unknown = runs.clone();
        unknown[3].cost_usd = None;
        let w = wasted_work(&unknown, &[(0, Some(0)), (1, Some(1))]);
        assert_eq!(w.total.wasted_cost_usd, None, "an unknown cost makes the waste's cost unknown");
        assert_eq!(w.total.cost_usd, None);
    }

    // TS (long.test.ts): 'time to awareness: the first note about the disruptor's files, else the first integration failure after its landing'
    #[test]
    fn time_to_awareness() {
        let t = PairTimes { write_ms: Some(1000.0), land_ms: Some(5000.0), first_integration_ms: Some(9000.0), feature_land_ms: Some(12_000.0), paths: vec!["pkg/h0.py".into()] };
        let ev = |kind, at_ms, path: Option<&str>| AwarenessEvent { task: 1, kind, at_ms, path: path.map(str::to_string) };
        let events = vec![
            ev(AwarenessKind::Note, 500.0, Some("pkg/h0.py")),  // before the write: not about it
            ev(AwarenessKind::Note, 2000.0, Some("pkg/m1.py")), // another file
            ev(AwarenessKind::Note, 3000.0, Some("pkg/h0.py")),
            ev(AwarenessKind::Rejection, 9000.0, None),
        ];
        let a = pair_awareness(1, &t, &events);
        assert_eq!(a.order, Order::DisruptorFirst);
        assert_eq!(a.aware, Some(Aware { kind: AwarenessKind::Note, at_ms: 3000.0 }));
        assert_eq!(a.from_write_ms, Some(2000.0));
        assert_eq!(a.from_land_ms, Some(-2000.0));
        assert!(a.noted_before_integration);
        // Without notes: the rejection after the landing.
        let a = pair_awareness(1, &t, &events[3..]);
        assert_eq!(a.aware, Some(Aware { kind: AwarenessKind::Rejection, at_ms: 9000.0 }));
        assert!(!a.noted_before_integration);
        // An integration failure before the disruptor landed is not about it.
        let a = pair_awareness(1, &t, &[ev(AwarenessKind::Conflict, 4000.0, None)]);
        assert_eq!(a.aware, None);
        assert_eq!(a.from_write_ms, None);
        // The feature landed first: feature-first.
        let a = pair_awareness(1, &PairTimes { feature_land_ms: Some(4000.0), ..t.clone() }, &[]);
        assert_eq!(a.order, Order::FeatureFirst);
        let a = pair_awareness(1, &PairTimes { land_ms: None, ..t }, &[]);
        assert_eq!(a.order, Order::FeatureFirst, "a disruptor that never landed");
    }

    // TS (long.test.ts): 'exposure: the share of the attempt's time and calls between the write and awareness'
    #[test]
    fn exposure_share_between_the_write_and_awareness() {
        assert_eq!(exposure(&[(0.0, 100.0)], Some(&[10.0, 30.0, 60.0, 90.0]), Some(25.0), Some(75.0)), (Some(0.5), Some(0.5)));
        assert_eq!(exposure(&[(0.0, 100.0), (200.0, 300.0)], None, Some(50.0), Some(250.0)), (Some(0.5), None));
        assert_eq!(exposure(&[(0.0, 100.0)], Some(&[]), Some(50.0), Some(60.0)), (Some(0.1), None));
        assert_eq!(exposure(&[(0.0, 100.0)], Some(&[1.0]), None, Some(60.0)), (None, None));
        assert_eq!(exposure(&[], Some(&[1.0]), Some(0.0), Some(60.0)), (None, Some(1.0)));
    }
}
