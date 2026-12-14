//! The offline history checker: the dependency graph of the recorded history (who read which
//! version of which file, who overwrote it) and its cycles, Adya-style (G0, G1c, G-single, G2), over transactions
//! from a boundary policy. `--reads read-committed` keeps only dependency reads (by symbol) and counts delivered
//! notices as reads (dirty reads, G-SIa); `read-set` adds the read-version rule (resting.rs).

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};

use indexmap::{IndexMap, IndexSet};
use mascc_stig_core::TxnRow;
use mascc_stig_git::git::{changed_files, diff_hunks, git_maybe};
use mascc_stig_lang::parse::{lang_for, symbols_ready};
use mascc_stig_lang::references::{NameRefs, Resolution};
use mascc_stig_lang::symbols::extract_symbols;
use mascc_stig_store::history::{group_calls, load_calls, load_ops, CallRef, Op, TxnGroup};
use mascc_stig_store::rusqlite::{params, params_from_iter, OptionalExtension};
use mascc_stig_store::{FromRow, Store};
use serde_json::{json, Map, Value};

use crate::checkpoints::attribute;
use crate::compat::UseJudgement;
use crate::resting::{check_resting, RestingOpts, RestingViolation};
use crate::si::{signature_written_by, txn_change, TxnChange};
use crate::symbolic::{footprint_of, hunk_symbols, read_workspace, show_at, OwnFootprint, To};
use crate::{Db, Error, Result};

pub use mascc_stig_store::history::BOUNDARY_POLICIES;

/// What each boundary policy means (src/boundaries.ts BOUNDARY_DOC).
pub fn boundary_doc(policy: &str) -> &'static str {
    match policy {
        "branch" => "one branch's work in one workspace, snapshot to integration (working definition)",
        "session" => "one top-level agent session (subagents folded in)",
        "session-split" => "one session, with each subagent its own transaction",
        "prompt" => "the calls caused by one user turn (prompt_id)",
        "head-epoch" => "the calls between two changes of the workspace's HEAD (the agent's own commits)",
        "checkpoint" => "a micro-transaction (v3): one of the branch's own commits, with the calls attributed to it (needs the repository)",
        _ => "",
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EdgeKind {
    Ww,
    Wr,
    Rw,
}

impl EdgeKind {
    pub fn as_str(self) -> &'static str {
        match self {
            EdgeKind::Ww => "ww",
            EdgeKind::Wr => "wr",
            EdgeKind::Rw => "rw",
        }
    }
    fn rank(self) -> u8 {
        match self {
            EdgeKind::Ww => 0,
            EdgeKind::Wr => 1,
            EdgeKind::Rw => 2,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Edge {
    pub from: usize,
    pub to: usize,
    pub kind: EdgeKind,
    pub path: String,
    pub evidence: (i64, i64),
    pub tentative: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CycleEdge {
    pub kind: EdgeKind,
    pub path: String,
    pub from: String,
    pub to: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Cycle {
    /// 'G0' | 'G1c' | 'G-single' | 'G2'
    pub class: &'static str,
    pub txns: Vec<String>,
    pub edges: Vec<CycleEdge>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TxnSummary {
    pub key: String,
    pub status: String,
    pub workspace: Option<String>,
    pub branch: Option<String>,
    pub calls: usize,
    pub first_ts: i64,
    pub last_ts: i64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct DirtyRead {
    pub reader: String,
    pub sender: i64,
    pub path: String,
    pub signatures: Option<Vec<String>>,
}

#[derive(Debug, Clone, Default)]
pub struct ReadVersion {
    pub lines_checked: i64,
    pub uses: i64,
    pub violations: Vec<RestingViolation>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Counts {
    pub g0: usize,
    pub g1c: usize,
    pub g_single: usize,
    pub g2: usize,
}

#[derive(Debug, Clone)]
pub struct HistoryReport {
    pub policy: String,
    pub granularity: String,
    pub transactions: Vec<TxnSummary>,
    pub edges: (usize, usize, usize),
    pub cycles: Vec<Cycle>,
    pub counts: Counts,
    /// 'all' | 'read-committed' | 'read-set'
    pub reads: &'static str,
    pub read_version: Option<ReadVersion>,
    pub dirty_reads: usize,
    pub dirty: Vec<DirtyRead>,
    pub dropped_edges: usize,
    /// 'serializable' | 'snapshot-isolation' | 'below-snapshot-isolation'
    pub verdict: &'static str,
    pub truncated: bool,
}

pub fn judgement_json(j: &UseJudgement) -> Value {
    let mut o = Map::new();
    o.insert("verdict".into(), json!(j.verdict.as_str()));
    o.insert("kind".into(), json!(j.kind.as_str()));
    o.insert("change".into(), json!(j.change));
    o.insert("use".into(), json!(j.use_));
    o.insert("diff".into(), json!(j.diff));
    if j.cosmetic {
        o.insert("cosmetic".into(), json!(true));
    }
    Value::Object(o)
}

/// A violation as the TypeScript object serializes (`--json`).
pub fn violation_json(v: &RestingViolation) -> Value {
    let mut o = Map::new();
    o.insert("txnId".into(), json!(v.txn_id));
    o.insert("file".into(), json!(v.file));
    o.insert("line".into(), json!(v.line));
    o.insert("symbol".into(), json!(v.symbol));
    o.insert("defFile".into(), json!(v.def_file));
    o.insert("restsOn".into(), json!(v.rests_on));
    o.insert("kind".into(), json!(v.kind));
    o.insert("restIface".into(), json!(v.rest_iface));
    o.insert("targetIface".into(), json!(v.target_iface));
    o.insert("dirty".into(), json!(v.dirty));
    o.insert("writtenAt".into(), json!(v.written_at));
    if let Some(s) = v.sender {
        o.insert("sender".into(), json!(s));
    }
    if let Some(s) = &v.peek_source {
        o.insert("peekSource".into(), json!(s));
    }
    if let Some(s) = v.severity {
        o.insert("severity".into(), json!(s.as_str()));
    }
    if let Some(j) = &v.judgement {
        o.insert("judgement".into(), judgement_json(j));
    }
    Value::Object(o)
}

impl HistoryReport {
    pub fn to_json(&self) -> Value {
        let mut o = Map::new();
        o.insert("policy".into(), json!(self.policy));
        o.insert("granularity".into(), json!(self.granularity));
        o.insert(
            "transactions".into(),
            Value::Array(
                self.transactions
                    .iter()
                    .map(|t| json!({"key": t.key, "status": t.status, "workspace": t.workspace, "branch": t.branch, "calls": t.calls, "firstTs": t.first_ts, "lastTs": t.last_ts}))
                    .collect(),
            ),
        );
        o.insert("edges".into(), json!({"ww": self.edges.0, "wr": self.edges.1, "rw": self.edges.2}));
        o.insert(
            "cycles".into(),
            Value::Array(
                self.cycles
                    .iter()
                    .map(|c| {
                        json!({"class": c.class, "txns": c.txns, "edges": c.edges.iter().map(|e| json!({"kind": e.kind.as_str(), "path": e.path, "from": e.from, "to": e.to})).collect::<Vec<_>>()})
                    })
                    .collect(),
            ),
        );
        o.insert("counts".into(), json!({"G0": self.counts.g0, "G1c": self.counts.g1c, "G-single": self.counts.g_single, "G2": self.counts.g2}));
        o.insert("reads".into(), json!(self.reads));
        if let Some(r) = &self.read_version {
            o.insert(
                "readVersion".into(),
                json!({"linesChecked": r.lines_checked, "uses": r.uses, "violations": r.violations.iter().map(violation_json).collect::<Vec<_>>()}),
            );
        }
        o.insert("dirtyReads".into(), json!(self.dirty_reads));
        o.insert(
            "dirty".into(),
            Value::Array(self.dirty.iter().map(|d| json!({"reader": d.reader, "sender": d.sender, "path": d.path, "signatures": d.signatures})).collect()),
        );
        o.insert("droppedEdges".into(), json!(self.dropped_edges));
        o.insert("verdict".into(), json!(self.verdict));
        o.insert("truncated".into(), json!(self.truncated));
        Value::Object(o)
    }
}

/// The repository and target tip, for per-read dependency analysis.
#[derive(Debug, Clone)]
pub struct HistoryRepo {
    pub cwd: String,
    pub target_tip: String,
}

#[derive(Debug, Clone)]
pub struct HistoryOptions {
    pub policy: String,
    /// 'file' | 'range'
    pub granularity: String,
    pub include_open: bool,
    pub max_cycles: usize,
    /// 'all' | 'read-committed' | 'read-set'
    pub reads: String,
    pub repo: Option<HistoryRepo>,
}

fn overlap(a: &Op, b: &Op) -> bool {
    match (a.start, a.end, b.start, b.end) {
        (Some(as_), Some(ae), Some(bs), Some(be)) => as_ <= be && bs <= ae,
        _ => true,
    }
}

fn same_item(a: &Op, b: &Op, g: &str) -> bool {
    if a.path != b.path {
        return false;
    }
    if g == "file" {
        return true;
    }
    if a.v_before.is_some() && a.v_before == b.v_before {
        return overlap(a, b);
    }
    true
}

fn pure_insertion(o: &Op) -> bool {
    o.mode == "write" && matches!((o.start, o.end), (Some(s), Some(e)) if e < s)
}

fn same_written_item(a: &Op, b: &Op, g: &str) -> bool {
    if g == "range" && (pure_insertion(a) || pure_insertion(b)) {
        return false;
    }
    same_item(a, b, g)
}

/// Per-read refinements of the graph.
pub struct PerRead<'a> {
    pub depends: &'a dyn Fn(usize, usize, &str) -> bool,
    pub saw_landed: &'a dyn Fn(usize, &[Option<String>]) -> bool,
    pub refreshes: &'a dyn Fn(usize, i64) -> Vec<String>,
    pub writes_file: &'a dyn Fn(usize, &str) -> bool,
    pub noticed_since: &'a dyn Fn(usize, usize, &str, i64) -> bool,
}

/// The dependency graph's edges (src/history.ts buildGraph).
pub fn build_graph(groups: &[TxnGroup], ops: &HashMap<i64, Vec<Op>>, granularity: &str, per_read: Option<&PerRead>, dropped: &mut usize) -> Vec<Edge> {
    let ops_of: Vec<Vec<&Op>> = groups.iter().map(|g| g.calls.iter().flat_map(|c| ops.get(&c.call_id).into_iter().flatten()).collect()).collect();
    let reads: Vec<Vec<&Op>> = ops_of.iter().map(|os| os.iter().copied().filter(|o| o.mode == "read").collect()).collect();
    let writes: Vec<Vec<&Op>> = ops_of
        .iter()
        .enumerate()
        .map(|(i, os)| {
            os.iter()
                .copied()
                .filter(|o| o.mode == "write" && !(o.v_before.is_some() && o.v_before == o.v_after) && per_read.is_none_or(|p| (p.writes_file)(i, &o.path)))
                .collect()
        })
        .collect();
    let produced: Vec<HashSet<&str>> = writes.iter().map(|ws| ws.iter().filter_map(|w| w.v_after.as_deref()).filter(|s| !s.is_empty()).collect()).collect();
    let mut edges: Vec<Edge> = vec![];
    let mut seen: HashSet<String> = HashSet::new();
    let mut add = |e: Edge, edges: &mut Vec<Edge>| {
        let k = format!("{}>{}:{}:{}", e.from, e.to, e.kind.as_str(), e.path);
        if seen.insert(k) {
            edges.push(e);
        }
    };
    let order = |i: usize| groups[i].commit_rev;
    let first_write = |i: usize, path: &str| writes[i].iter().filter(|w| w.path == path).map(|w| w.ts).min().unwrap_or(i64::MAX);
    let visible = |i: usize, w: &Op, j: usize, r: &Op| -> bool {
        let (gi, gj) = (&groups[i], &groups[j]);
        if r.ts < w.ts {
            return false;
        }
        let writer_copy = w.workspace.as_ref().or(gi.workspace.as_ref());
        let read_copy = r.workspace.as_ref().or(gj.workspace.as_ref());
        if writer_copy.is_some() && read_copy == writer_copy {
            return true;
        }
        gi.commit_rev.is_some_and(|c| gj.first_rev > c)
    };
    let n = groups.len();
    for i in 0..n {
        for j in 0..n {
            if i == j {
                continue;
            }
            // wr: j read a version i produced.
            for r in &reads[j] {
                let Some(vb) = r.v_before.as_deref() else { continue };
                if !produced[i].contains(vb) {
                    continue;
                }
                let w = writes[i].iter().find(|x| x.v_after.as_deref() == Some(vb) && visible(i, x, j, r));
                if let Some(w) = w {
                    if per_read.is_some_and(|p| !(p.depends)(j, i, &r.path)) {
                        *dropped += 1;
                    } else {
                        add(Edge { from: i, to: j, kind: EdgeKind::Wr, path: r.path.clone(), evidence: (w.access_id, r.access_id), tentative: false }, &mut edges);
                    }
                }
            }
            // rw: i read v of x, j overwrote v, and i never saw any of j's versions of x.
            for r in &reads[i] {
                if r.v_before.is_none() {
                    continue;
                }
                let saw_j = reads[i].iter().any(|rr| rr.path == r.path && rr.v_before.is_some() && writes[j].iter().any(|w| w.v_after == rr.v_before && visible(j, w, i, rr)));
                let own = writes[i].iter().any(|w| w.v_after == r.v_before && w.ts <= r.ts);
                if saw_j || own {
                    continue;
                }
                if let Some(p) = per_read {
                    let mut heads: Vec<Option<String>> = reads[i].iter().filter(|rr| rr.path == r.path && rr.ts >= r.ts).map(|rr| rr.head.clone()).collect();
                    heads.extend((p.refreshes)(i, r.ts).into_iter().map(Some));
                    if (p.saw_landed)(j, &heads) {
                        continue;
                    }
                    if (p.noticed_since)(i, j, &r.path, r.ts) {
                        continue;
                    }
                }
                let unseen = |x: &Op| !visible(j, x, i, r);
                let w = writes[j]
                    .iter()
                    .find(|x| same_item(r, x, granularity) && (x.v_before == r.v_before || x.v_before.is_none()) && unseen(x))
                    .or_else(|| writes[j].iter().find(|x| x.path == r.path && granularity == "file" && unseen(x)));
                if let Some(w) = w {
                    if per_read.is_some_and(|p| !(p.depends)(i, j, &r.path)) {
                        *dropped += 1;
                    } else {
                        add(Edge { from: i, to: j, kind: EdgeKind::Rw, path: r.path.clone(), evidence: (r.access_id, w.access_id), tentative: false }, &mut edges);
                    }
                }
            }
            // ww: both wrote x; i's write installed first.
            if i < j {
                for wi in &writes[i] {
                    let Some(wj) = writes[j].iter().find(|x| same_written_item(wi, x, granularity)) else { continue };
                    let both = order(i).is_some() && order(j).is_some();
                    let i_first = if both { order(i) <= order(j) } else { first_write(i, &wi.path) <= first_write(j, &wi.path) };
                    let e = if i_first {
                        Edge { from: i, to: j, kind: EdgeKind::Ww, path: wi.path.clone(), evidence: (wi.access_id, wj.access_id), tentative: !both }
                    } else {
                        Edge { from: j, to: i, kind: EdgeKind::Ww, path: wi.path.clone(), evidence: (wj.access_id, wi.access_id), tentative: !both }
                    };
                    add(e, &mut edges);
                }
            }
        }
    }
    edges
}

/// Tarjan's strongly connected components (the TypeScript build's order).
fn sccs(n: usize, adj: &[Vec<usize>]) -> Vec<Vec<usize>> {
    struct S<'a> {
        index: usize,
        idx: Vec<Option<usize>>,
        low: Vec<usize>,
        on_stack: Vec<bool>,
        stack: Vec<usize>,
        out: Vec<Vec<usize>>,
        adj: &'a [Vec<usize>],
    }
    fn strong(s: &mut S, v: usize) {
        s.idx[v] = Some(s.index);
        s.low[v] = s.index;
        s.index += 1;
        s.stack.push(v);
        s.on_stack[v] = true;
        for &w in &s.adj[v] {
            match s.idx[w] {
                None => {
                    strong(s, w);
                    s.low[v] = s.low[v].min(s.low[w]);
                }
                Some(iw) if s.on_stack[w] => s.low[v] = s.low[v].min(iw),
                _ => {}
            }
        }
        if Some(s.low[v]) == s.idx[v] {
            let mut comp = vec![];
            loop {
                let w = s.stack.pop().unwrap();
                s.on_stack[w] = false;
                comp.push(w);
                if w == v {
                    break;
                }
            }
            s.out.push(comp);
        }
    }
    let mut s = S { index: 0, idx: vec![None; n], low: vec![0; n], on_stack: vec![false; n], stack: vec![], out: vec![], adj };
    for v in 0..n {
        if s.idx[v].is_none() {
            strong(&mut s, v);
        }
    }
    s.out
}

pub fn classify(kinds: &[EdgeKind]) -> &'static str {
    let rw = kinds.iter().filter(|k| **k == EdgeKind::Rw).count();
    if rw >= 2 {
        "G2"
    } else if rw == 1 {
        "G-single"
    } else if kinds.contains(&EdgeKind::Wr) {
        "G1c"
    } else {
        "G0"
    }
}

/// Enumerate simple cycles inside each SCC (bounded), one edge per hop, preferring the least anomalous kind.
fn find_cycles(groups: &[TxnGroup], edges: &[Edge], max_cycles: usize) -> (Vec<Cycle>, bool) {
    let n = groups.len();
    let mut adj: Vec<Vec<usize>> = vec![vec![]; n];
    let mut between: HashMap<(usize, usize), Vec<&Edge>> = HashMap::new();
    for e in edges {
        let k = (e.from, e.to);
        if !between.contains_key(&k) {
            adj[e.from].push(e.to);
        }
        between.entry(k).or_default().push(e);
    }
    struct Ctx<'a> {
        groups: &'a [TxnGroup],
        adj: &'a [Vec<usize>],
        between: &'a HashMap<(usize, usize), Vec<&'a Edge>>,
        max: usize,
        cycles: Vec<Cycle>,
        seen: HashSet<String>,
        truncated: bool,
    }
    fn dfs(c: &mut Ctx, s: usize, v: usize, in_comp: &HashSet<usize>, path: &mut Vec<usize>, on_path: &mut HashSet<usize>) {
        if c.cycles.len() >= c.max {
            c.truncated = true;
            return;
        }
        for &w in &c.adj[v] {
            if !in_comp.contains(&w) || w < s {
                continue;
            }
            if w == s && path.len() > 1 {
                let hops: Vec<&Edge> = (0..path.len())
                    .map(|k| {
                        let (a, b) = (path[k], path[(k + 1) % path.len()]);
                        let mut es = c.between[&(a, b)].clone();
                        es.sort_by_key(|e| e.kind.rank());
                        es[0]
                    })
                    .collect();
                let sig = hops.iter().map(|h| format!("{}>{}", h.from, h.to)).collect::<Vec<_>>().join(",");
                if c.seen.insert(sig) {
                    let kinds: Vec<EdgeKind> = hops.iter().map(|h| h.kind).collect();
                    let cy = Cycle {
                        class: classify(&kinds),
                        txns: path.iter().map(|p| c.groups[*p].key.clone()).collect(),
                        edges: hops.iter().map(|h| CycleEdge { kind: h.kind, path: h.path.clone(), from: c.groups[h.from].key.clone(), to: c.groups[h.to].key.clone() }).collect(),
                    };
                    c.cycles.push(cy);
                }
            } else if !on_path.contains(&w) && path.len() < 6 {
                path.push(w);
                on_path.insert(w);
                dfs(c, s, w, in_comp, path, on_path);
                path.pop();
                on_path.remove(&w);
            }
        }
    }
    let mut c = Ctx { groups, adj: &adj, between: &between, max: max_cycles, cycles: vec![], seen: HashSet::new(), truncated: false };
    for comp in sccs(n, &adj) {
        if comp.len() < 2 {
            continue;
        }
        let in_comp: HashSet<usize> = comp.iter().copied().collect();
        let mut nodes = comp.clone();
        nodes.sort();
        for s in nodes {
            let mut path = vec![s];
            let mut on_path: HashSet<usize> = [s].into_iter().collect();
            dfs(&mut c, s, s, &in_comp, &mut path, &mut on_path);
        }
    }
    (c.cycles, c.truncated)
}

/// Bring transaction statuses in line with git first, as check and land do: `sync_lifecycle` in one store transaction.
pub fn sync_lifecycle_in_tx(db: &Db, ctx: &crate::RepoContext, target: &str, now: i64) -> Result<Vec<crate::lifecycle::LifecycleChange>> {
    let mut err: Option<Error> = None;
    let out = db.with_tx(|db| {
        crate::lifecycle::sync_lifecycle(db, ctx, target, now).map_err(|e| {
            let m = e.to_string();
            err = Some(e);
            mascc_stig_store::StoreError::Other(m)
        })
    });
    match (out, err) {
        (_, Some(e)) => Err(e),
        (Ok(c), None) => Ok(c),
        (Err(e), None) => Err(e.into()),
    }
}

pub fn analyze_history(db: &Db, opts: &HistoryOptions) -> Result<HistoryReport> {
    let calls = load_calls(db)?;
    let resting = opts.reads == "read-set";
    if (resting || opts.policy == "checkpoint") && opts.repo.is_none() {
        return Err(Error::Msg("history --reads read-set and --txn-policy checkpoint need the repository".into()));
    }
    let cps = if opts.policy == "checkpoint" || resting { Some(checkpoint_index(db, opts.repo.as_ref().unwrap())?) } else { None };
    let key_of = |c: &CallRef| -> Option<String> { if c.branch_txn.is_some() { cps.as_ref().unwrap().key_of(c) } else { None } };
    let mut all = group_calls(db, &opts.policy, calls, if opts.policy == "checkpoint" { Some(&key_of) } else { None })?;
    if opts.policy == "checkpoint" {
        for g in &mut all {
            cps.as_ref().unwrap().apply_status(g);
        }
    }
    let groups: Vec<TxnGroup> = all.into_iter().filter(|g| g.status != "aborted" && (opts.include_open || g.status == "committed")).collect();
    let ops = load_ops(db)?;
    let per_read = opts.reads == "read-committed" || resting;
    if per_read && opts.repo.is_none() {
        return Err(Error::Msg("history --reads read-committed needs the repository".into()));
    }
    let dep = if per_read { Some(Deps::new(db, &groups, opts.repo.as_ref().unwrap())) } else { None };
    let mut dropped = 0usize;
    let edges = match &dep {
        Some(d) => {
            let depends = |r: usize, w: usize, p: &str| d.depends(r, w, p);
            let saw_landed = |w: usize, heads: &[Option<String>]| d.saw_landed(w, heads);
            let refreshes = |g: usize, since: i64| d.refreshes(g, since);
            let writes_file = |g: usize, p: &str| d.writes_file(g, p);
            let noticed_since = |i: usize, j: usize, p: &str, since: i64| d.noticed_since(i, j, p, since);
            let pr = PerRead { depends: &depends, saw_landed: &saw_landed, refreshes: &refreshes, writes_file: &writes_file, noticed_since: &noticed_since };
            build_graph(&groups, &ops, &opts.granularity, Some(&pr), &mut dropped)
        }
        None => build_graph(&groups, &ops, &opts.granularity, None, &mut dropped),
    };
    if let Some(e) = dep.as_ref().and_then(|d| d.err.borrow_mut().take()) {
        return Err(e);
    }
    let (cycles, truncated) = find_cycles(&groups, &edges, opts.max_cycles);
    let mut counts = Counts::default();
    for c in &cycles {
        match c.class {
            "G0" => counts.g0 += 1,
            "G1c" => counts.g1c += 1,
            "G-single" => counts.g_single += 1,
            _ => counts.g2 += 1,
        }
    }
    let mut dirty = match &dep {
        Some(d) if !resting => d.dirty_reads()?,
        _ => vec![],
    };
    let mut read_version: Option<ReadVersion> = None;
    if resting {
        let mut rv = ReadVersion::default();
        let repo = opts.repo.as_ref().unwrap();
        for unit in cps.as_ref().unwrap().committed_units(db, repo, &groups, &opts.policy)? {
            let r = check_resting(db, &repo.cwd, &unit.txn, &unit.from, &unit.to, &unit.x, unit.landed_at, unit.result.as_deref(), &RestingOpts::default())?;
            rv.lines_checked += r.lines_checked;
            rv.uses += r.uses;
            rv.violations.extend(r.violations);
        }
        dirty = rv
            .violations
            .iter()
            .filter(|v| v.dirty)
            .map(|v| DirtyRead { reader: format!("branch:{}", v.txn_id), sender: -1, path: v.def_file.clone(), signatures: Some(vec![v.symbol.clone()]) })
            .collect();
        read_version = Some(rv);
    }
    let dirty_reads = dirty.len();
    let stale = read_version.as_ref().map(|r| r.violations.iter().filter(|v| !v.dirty).count()).unwrap_or(0);
    let verdict = if counts.g0 + counts.g1c + counts.g_single + dirty_reads + stale > 0 {
        "below-snapshot-isolation"
    } else if counts.g2 > 0 {
        "snapshot-isolation"
    } else {
        "serializable"
    };
    let count = |k: EdgeKind| edges.iter().filter(|e| e.kind == k).count();
    Ok(HistoryReport {
        policy: opts.policy.clone(),
        granularity: opts.granularity.clone(),
        transactions: groups
            .iter()
            .map(|g| TxnSummary {
                key: g.key.clone(),
                status: g.status.to_string(),
                workspace: g.workspace.clone(),
                branch: g.branch.clone(),
                calls: g.calls.len(),
                first_ts: g.first_ts,
                last_ts: g.last_ts,
            })
            .collect(),
        edges: (count(EdgeKind::Ww), count(EdgeKind::Wr), count(EdgeKind::Rw)),
        cycles,
        counts,
        reads: if resting {
            "read-set"
        } else if per_read {
            "read-committed"
        } else {
            "all"
        },
        read_version,
        dirty_reads,
        dirty,
        dropped_edges: dropped,
        verdict,
        truncated,
    })
}

/// One change's footprint and the symbols it changed per file (None: depend on anything).
struct GroupChange {
    footprint: OwnFootprint,
    changed: IndexMap<String, Option<IndexSet<String>>>,
    signatures: IndexMap<String, Option<IndexSet<String>>>,
}

fn is_signature_label(label: &str) -> bool {
    ["(signature)", "(signature+", "+signature)", "+signature+"].iter().any(|p| label.contains(p))
}

/// Per-read dependency analysis (src/history.ts dependencies). Errors from the store are kept in `err` (the graph's
/// callbacks can't return them) and reported after the graph is built.
struct Deps<'a> {
    db: &'a Db,
    groups: &'a [TxnGroup],
    repo: &'a HistoryRepo,
    by_txn: RefCell<HashMap<i64, Option<TxnChange>>>,
    txn_cache: RefCell<HashMap<i64, Option<std::rc::Rc<GroupChange>>>>,
    cache: RefCell<HashMap<usize, Option<std::rc::Rc<GroupChange>>>>,
    ancestor: RefCell<HashMap<String, bool>>,
    last_write_ts: RefCell<HashMap<String, Option<i64>>>,
    err: RefCell<Option<Error>>,
}

impl<'a> Deps<'a> {
    fn new(db: &'a Db, groups: &'a [TxnGroup], repo: &'a HistoryRepo) -> Deps<'a> {
        Deps {
            db,
            groups,
            repo,
            by_txn: Default::default(),
            txn_cache: Default::default(),
            cache: Default::default(),
            ancestor: Default::default(),
            last_write_ts: Default::default(),
            err: Default::default(),
        }
    }

    fn keep<T>(&self, r: Result<T>, dflt: T) -> T {
        match r {
            Ok(v) => v,
            Err(e) => {
                self.err.borrow_mut().get_or_insert(e);
                dflt
            }
        }
    }

    fn change(&self, id: i64) -> Option<TxnChange> {
        if let Some(c) = self.by_txn.borrow().get(&id) {
            return c.clone();
        }
        let c = (|| -> Result<Option<TxnChange>> {
            match self.db.get_txn(id)? {
                Some(t) => txn_change(self.db, &self.repo.cwd, &t, &self.repo.target_tip),
                None => Ok(None),
            }
        })();
        let c = self.keep(c, None);
        self.by_txn.borrow_mut().insert(id, c.clone());
        c
    }

    fn of_txn(&self, id: i64) -> Option<std::rc::Rc<GroupChange>> {
        if let Some(c) = self.txn_cache.borrow().get(&id) {
            return c.clone();
        }
        let c = self.change(id);
        let mut out: Option<GroupChange> = None;
        if let Some(c) = c.filter(|_| symbols_ready()) {
            let cwd = self.repo.cwd.as_str();
            let files = match &c.to {
                To::Commit(t) => changed_files(cwd, &c.from, t),
                To::Workspace(w) => crate::workspaces::content(w).map(|x| x.changed_since(&c.from)).unwrap_or_default(),
            };
            let mut g = GroupChange { footprint: footprint_of(cwd, &c.from, &c.to, &files), changed: IndexMap::new(), signatures: IndexMap::new() };
            for file in &files {
                let lang = lang_for(file);
                let before = show_at(cwd, &c.from, file).unwrap_or_default();
                let after = match &c.to {
                    To::Commit(t) => show_at(cwd, t, file),
                    To::Workspace(w) => read_workspace(w, file),
                }
                .unwrap_or_default();
                let hunks = match &c.to {
                    To::Commit(t) => diff_hunks(cwd, &c.from, t, file),
                    To::Workspace(w) => crate::gitcache::workspace_hunks(w, &c.from, file),
                };
                let (mut names, mut sigs): (Option<IndexSet<String>>, Option<IndexSet<String>>) = match lang {
                    Some(_) => (Some(IndexSet::new()), Some(IndexSet::new())),
                    None => (None, None),
                };
                if let Some(lang) = lang {
                    for h in &hunks {
                        let Some(syms) = hunk_symbols(h, &before, &after, lang) else {
                            names = None;
                            sigs = None;
                            break;
                        };
                        for x in syms {
                            if is_signature_label(&x.label) {
                                sigs.as_mut().unwrap().insert(x.qualname.clone());
                            }
                            names.as_mut().unwrap().insert(x.qualname);
                        }
                    }
                }
                g.changed.insert(file.clone(), names);
                g.signatures.insert(file.clone(), sigs);
            }
            out = Some(g);
        }
        let out = out.map(std::rc::Rc::new);
        self.txn_cache.borrow_mut().insert(id, out.clone());
        out
    }

    fn group_change(&self, i: usize) -> Option<std::rc::Rc<GroupChange>> {
        if let Some(c) = self.cache.borrow().get(&i) {
            return c.clone();
        }
        let g = &self.groups[i];
        let mut out: Option<GroupChange> = if g.branch_txns.is_empty() {
            None
        } else {
            Some(GroupChange { footprint: OwnFootprint { refs: NameRefs::new(None), modified: IndexSet::new() }, changed: IndexMap::new(), signatures: IndexMap::new() })
        };
        for id in &g.branch_txns {
            let c = if out.is_some() { self.of_txn(*id) } else { None };
            let (Some(c), Some(o)) = (c, out.as_mut()) else {
                out = None;
                break;
            };
            o.footprint.refs.merge(&c.footprint.refs);
            for x in &c.footprint.modified {
                o.footprint.modified.insert(x.clone());
            }
            for (src, dst) in [(&c.changed, &mut o.changed), (&c.signatures, &mut o.signatures)] {
                for (file, names) in src {
                    let merged = match (dst.get(file), names) {
                        (Some(None), _) | (_, None) => None,
                        (prev, Some(n)) => {
                            let mut s: IndexSet<String> = prev.cloned().flatten().unwrap_or_default();
                            s.extend(n.iter().cloned());
                            Some(s)
                        }
                    };
                    dst.insert(file.clone(), merged);
                }
            }
        }
        let out = out.map(std::rc::Rc::new);
        self.cache.borrow_mut().insert(i, out.clone());
        out
    }

    fn depends_on(r: Option<&GroupChange>, w: Option<&GroupChange>, path: &str, signatures: bool) -> bool {
        let (Some(r), Some(w)) = (r, w) else { return true };
        let map = if signatures { &w.signatures } else { &w.changed };
        let Some(names) = map.get(path) else { return false };
        let Some(names) = names else { return true };
        for q in names {
            let mine = r.footprint.modified.contains(&format!("{path}:{q}"));
            let uses = r.footprint.refs.resolves(path, q, &[]) != Resolution::No;
            if if signatures { uses && !mine } else { uses || mine } {
                return true;
            }
        }
        false
    }

    fn depends(&self, reader: usize, writer: usize, path: &str) -> bool {
        Self::depends_on(self.group_change(reader).as_deref(), self.group_change(writer).as_deref(), path, false)
    }

    fn sig_text(content: Option<&str>, file: &str, q: &str) -> Option<String> {
        let lang = lang_for(file)?;
        extract_symbols(content?, lang).into_iter().find(|x| x.qualname == q).map(|x| x.signature_text)
    }

    fn sender_text(&self, c: &TxnChange, file: &str) -> Option<String> {
        match &c.to {
            To::Commit(t) => show_at(&self.repo.cwd, t, file),
            To::Workspace(w) => read_workspace(w, file),
        }
    }

    /// Did the target, when `g` landed, have the sender's final signature of every symbol in `qs`?
    fn satisfied_at_landing(&self, g: &TxnGroup, sender: i64, file: &str, qs: &[String]) -> Result<bool> {
        let Some(c) = self.change(sender) else { return Ok(false) };
        let sender_text = self.sender_text(&c, file);
        let mut tips: Vec<Option<String>> = vec![];
        for id in &g.branch_txns {
            let tip: Option<String> = self
                .db
                .conn()
                .query_row("SELECT target_tip AS tip FROM commit_rec WHERE txn_id = ? AND result = 'landed' ORDER BY id DESC LIMIT 1", params![id], |r| r.get(0))
                .optional()?
                .flatten();
            tips.push(tip);
        }
        if tips.is_empty() || tips.iter().any(|t| t.is_none()) {
            return Ok(false);
        }
        Ok(tips.iter().all(|tip| {
            let at_landing = show_at(&self.repo.cwd, tip.as_ref().unwrap(), file);
            qs.iter().all(|q| {
                let want = Self::sig_text(sender_text.as_deref(), file, q);
                want.is_some() && Self::sig_text(at_landing.as_deref(), file, q) == want
            })
        }))
    }

    fn dirty_reads(&self) -> Result<Vec<DirtyRead>> {
        let mut group_of_txn: HashMap<i64, usize> = HashMap::new();
        for (i, g) in self.groups.iter().enumerate() {
            for t in &g.branch_txns {
                group_of_txn.insert(*t, i);
            }
        }
        let rows: Vec<(i64, i64, String, Option<i64>)> = {
            let mut st = self.db.conn().prepare(
                "SELECT recipient_txn AS r, source_txn AS s, path, MAX(delivered_rev) AS until FROM notification
                WHERE delivered_at IS NOT NULL AND recipient_txn IS NOT NULL AND source_txn IS NOT NULL AND path IS NOT NULL AND coalesce_key LIKE 'live:%'
                GROUP BY recipient_txn, source_txn, path",
            )?;
            let rows = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?;
            rows.collect::<std::result::Result<_, _>>()?
        };
        let mut out = vec![];
        for (rcp, s, path, until) in rows {
            let Some(&i) = group_of_txn.get(&rcp) else { continue };
            let gi = &self.groups[i];
            let Some(gi_commit) = gi.commit_rev.filter(|_| gi.status == "committed") else { continue };
            let j = group_of_txn.get(&s).copied();
            if j == Some(i) {
                continue;
            }
            let Some(sender) = self.db.get_txn(s)? else { continue };
            let sender_commit = match j {
                Some(j) => self.groups[j].commit_rev,
                None if sender.status == "committed" => sender.ended_rev,
                None => None,
            };
            if sender_commit.is_some_and(|sc| sc <= gi_commit) {
                continue;
            }
            let w = match j {
                Some(j) => self.group_change(j),
                None => self.of_txn(s),
            };
            let r = self.group_change(i);
            if !Self::depends_on(r.as_deref(), w.as_deref(), &path, true) {
                continue;
            }
            let told: Option<IndexSet<String>> = {
                let c = self.change(s);
                let content = c.as_ref().and_then(|c| self.sender_text(c, &path));
                match w.as_ref().and_then(|w| w.signatures.get(&path).cloned().flatten()) {
                    Some(all) => {
                        let mut set = IndexSet::new();
                        for q in all {
                            if signature_written_by(self.db, s, &path, &q, content.as_deref(), until.unwrap_or(0))? {
                                set.insert(q);
                            }
                        }
                        Some(set)
                    }
                    None => None,
                }
            };
            if let Some(t) = &told {
                let any = t.iter().any(|q| match &r {
                    None => true,
                    Some(r) => r.footprint.refs.resolves(&path, q, &[]) != Resolution::No && !r.footprint.modified.contains(&format!("{path}:{q}")),
                });
                if !any {
                    continue;
                }
            }
            let sigs: Option<IndexSet<String>> = told.clone().or_else(|| w.as_ref().and_then(|w| w.signatures.get(&path).cloned().flatten()));
            if let Some(sg) = &sigs {
                let qs: Vec<String> = sg.iter().cloned().collect();
                if self.satisfied_at_landing(gi, s, &path, &qs)? {
                    continue;
                }
            }
            out.push(DirtyRead {
                reader: gi.key.clone(),
                sender: s,
                path: path.clone(),
                signatures: if w.is_some() { sigs.map(|s| s.into_iter().collect()) } else { None },
            });
        }
        Ok(out)
    }

    fn is_ancestor(&self, a: &str, b: &str) -> bool {
        let k = format!("{a}>{b}");
        if let Some(v) = self.ancestor.borrow().get(&k) {
            return *v;
        }
        let v = git_maybe(&self.repo.cwd, &["merge-base", "--is-ancestor", a, b]).is_some();
        self.ancestor.borrow_mut().insert(k, v);
        v
    }

    fn landed_of(&self, j: usize) -> Option<Vec<String>> {
        let mut out = vec![];
        for id in &self.groups[j].branch_txns {
            let c = self.change(*id)?;
            let To::Commit(t) = &c.to else { return None };
            if !c.landed_in {
                return None;
            }
            out.push(t.clone());
        }
        if out.is_empty() {
            None
        } else {
            Some(out)
        }
    }

    fn saw_landed(&self, writer: usize, heads: &[Option<String>]) -> bool {
        let Some(landed) = self.landed_of(writer) else { return false };
        heads.iter().any(|h| h.as_ref().is_some_and(|h| landed.iter().all(|c| self.is_ancestor(c, h))))
    }

    fn refreshes(&self, i: usize, since: i64) -> Vec<String> {
        let ids = &self.groups[i].branch_txns;
        if ids.is_empty() {
            return vec![];
        }
        let r = (|| -> Result<Vec<String>> {
            let sql = format!(
                "SELECT detail_json AS d FROM txn_event WHERE kind = 'refresh' AND rev >= ? AND txn_id IN ({})",
                ids.iter().map(|_| "?").collect::<Vec<_>>().join(", ")
            );
            let mut st = self.db.conn().prepare(&sql)?;
            let mut p: Vec<i64> = vec![since];
            p.extend(ids.iter().copied());
            let rows: Vec<Option<String>> = st.query_map(params_from_iter(p), |r| r.get(0))?.collect::<std::result::Result<_, _>>()?;
            Ok(rows
                .into_iter()
                .flatten()
                .filter_map(|d| serde_json::from_str::<Value>(&d).ok().and_then(|v| v.get("to").and_then(|t| t.as_str()).map(String::from)))
                .collect())
        })();
        self.keep(r, vec![])
    }

    fn writes_file(&self, i: usize, path: &str) -> bool {
        match self.group_change(i) {
            None => true,
            Some(g) => g.changed.contains_key(path),
        }
    }

    fn noticed_since(&self, i: usize, j: usize, path: &str, since: i64) -> bool {
        let (ri, sj) = (&self.groups[i].branch_txns, &self.groups[j].branch_txns);
        if ri.is_empty() || sj.is_empty() {
            return false;
        }
        let r = (|| -> Result<bool> {
            let q = |n: usize| (0..n).map(|_| "?").collect::<Vec<_>>().join(", ");
            let sql = format!(
                "SELECT source_txn AS s, delivered_rev AS at FROM notification WHERE delivered_at IS NOT NULL AND delivered_rev >= ? AND path = ? AND coalesce_key LIKE 'live:%'
         AND recipient_txn IN ({}) AND source_txn IN ({})",
                q(ri.len()),
                q(sj.len())
            );
            let mut st = self.db.conn().prepare(&sql)?;
            let mut p: Vec<mascc_stig_store::rusqlite::types::Value> = vec![since.into(), path.to_string().into()];
            p.extend(ri.iter().map(|x| (*x).into()));
            p.extend(sj.iter().map(|x| (*x).into()));
            let rows: Vec<(i64, Option<i64>)> = st.query_map(params_from_iter(p), |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<std::result::Result<_, _>>()?;
            for (s, at) in rows {
                let k = format!("{s}\t{path}");
                let lw = self.last_write_ts.borrow().get(&k).copied();
                let lw = match lw {
                    Some(v) => v,
                    None => {
                        let v: Option<i64> = self.db.conn().query_row(
                            "SELECT MAX(COALESCE(c.rev_post, c.rev_pre)) AS ts FROM access a JOIN call c ON c.id = a.call_id JOIN resource res ON res.id = a.resource_id
                    WHERE c.txn_id = ? AND a.mode = 'write' AND res.path = ?",
                            params![s, path],
                            |r| r.get(0),
                        )?;
                        self.last_write_ts.borrow_mut().insert(k, v);
                        v
                    }
                };
                if let (Some(lw), Some(at)) = (lw, at) {
                    if lw <= at {
                        return Ok(true);
                    }
                }
            }
            Ok(false)
        })();
        self.keep(r, false)
    }
}

/// A committed unit the read-version rule checks.
struct Unit {
    txn: TxnRow,
    from: String,
    to: String,
    x: String,
    landed_at: Option<i64>,
    result: Option<String>,
}

#[derive(Clone)]
struct Landing {
    x: String,
    at: Option<i64>,
    result: Option<String>,
}

struct CpInfo {
    txn: TxnRow,
    commit: Option<String>,
    parent: Option<String>,
    status: String,
    landed_at: Option<i64>,
    x: Option<String>,
    result: Option<String>,
}

/// Checkpoint attribution for every transaction (src/history.ts checkpointIndex).
struct CheckpointIndex {
    by_call: HashMap<i64, String>,
    info: HashMap<String, CpInfo>,
    txns: Vec<TxnRow>,
    landings: HashMap<i64, Option<Landing>>,
}

fn checkpoint_index(db: &Db, repo: &HistoryRepo) -> Result<CheckpointIndex> {
    let x = repo.target_tip.as_str();
    let cwd = repo.cwd.as_str();
    let txns: Vec<TxnRow> = {
        let mut st = db.conn().prepare("SELECT * FROM txn_workspace ORDER BY id")?;
        let rows = st.query_map([], TxnRow::from_row)?;
        rows.collect::<std::result::Result<_, _>>()?
    };
    let landing_of = |t: &TxnRow, tip: Option<&str>| -> Result<Option<Landing>> {
        let rec: Option<(Option<String>, Option<String>, Option<i64>)> = db
            .conn()
            .query_row(
                "SELECT target_tip AS x, candidate AS c, finished_rev AS at FROM commit_rec WHERE txn_id = ? AND result = 'landed' ORDER BY id DESC LIMIT 1",
                params![t.id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        if let Some((Some(rx), c, at)) = rec {
            return Ok(Some(Landing { x: rx, at, result: c }));
        }
        let Some(tip) = tip.filter(|_| t.status == "committed") else { return Ok(None) };
        let path = git_maybe(cwd, &["rev-list", "--first-parent", "--ancestry-path", &format!("{tip}..{x}")]).unwrap_or_default();
        let merge = path.split('\n').rfind(|s| !s.is_empty()).map(String::from);
        let before = merge.as_ref().and_then(|m| git_maybe(cwd, &["rev-parse", &format!("{m}^1")]));
        Ok(before.map(|b| Landing { x: b, at: t.ended_rev, result: merge }))
    };
    struct Partial {
        kept: HashSet<String>,
        x: Option<String>,
        at: i64,
    }
    let mut partials: HashMap<i64, Vec<Partial>> = HashMap::new();
    {
        let rows: Vec<(i64, Option<i64>, Option<String>)> = {
            let mut st = db.conn().prepare("SELECT txn_id AS t, rev AS ts, detail_json AS d FROM txn_event WHERE kind = 'partial'")?;
            let rows = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
            rows.collect::<std::result::Result<_, _>>()?
        };
        for (t, ts, d) in rows {
            let ts = ts.unwrap_or(0);
            let kept: HashSet<String> = d
                .and_then(|d| serde_json::from_str::<Value>(&d).ok())
                .and_then(|v| v.get("kept").and_then(|k| k.as_array()).map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()))
                .unwrap_or_default();
            let rec: Option<Option<String>> = db
                .conn()
                .query_row(
                    "SELECT target_tip AS x FROM commit_rec WHERE txn_id = ? AND result = 'partial' AND finished_rev <= ? ORDER BY id DESC LIMIT 1",
                    params![t, ts],
                    |r| r.get(0),
                )
                .optional()?;
            partials.entry(t).or_default().push(Partial { kept, x: rec.flatten(), at: ts });
        }
    }
    let mut by_call: HashMap<i64, String> = HashMap::new();
    let mut info: HashMap<String, CpInfo> = HashMap::new();
    let mut landings: HashMap<i64, Option<Landing>> = HashMap::new();
    for t in &txns {
        let Some(change) = txn_change(db, cwd, t, x)? else { continue };
        let tip = match &change.to {
            To::Commit(c) => Some(c.clone()),
            To::Workspace(w) => crate::workspaces::head(w),
        };
        let Some(mut tip) = tip else { continue };
        let mut from = change.from.clone();
        let parents: Vec<String> = git_maybe(cwd, &["rev-list", "--parents", "-n", "1", &tip]).unwrap_or_default().split(' ').skip(1).map(String::from).collect();
        if parents.len() == 2 {
            tip = parents[1].clone();
            from = git_maybe(cwd, &["merge-base", &parents[0], &parents[1]]).unwrap_or(from);
        }
        let a = attribute(db, t, cwd, &from, &tip)?;
        let landing = landing_of(t, Some(&tip))?;
        landings.insert(t.id, landing.clone());
        for (call, idx) in &a.by_call {
            by_call.insert(*call, format!("cp:{}:{idx}", t.id));
        }
        for i in 0..=a.checkpoints.len() {
            let c = a.checkpoints.get(i);
            let part = c.and_then(|c| partials.get(&t.id).and_then(|ps| ps.iter().find(|p| p.kept.contains(&c.commit))));
            let status = if part.is_some() || (t.status == "committed" && c.is_some()) {
                "committed"
            } else if t.status == "aborted" || t.status == "committed" {
                "aborted"
            } else {
                "open"
            };
            let committed = status == "committed";
            info.insert(
                format!("cp:{}:{i}", t.id),
                CpInfo {
                    txn: t.clone(),
                    commit: c.map(|c| c.commit.clone()),
                    parent: c.and_then(|c| git_maybe(cwd, &["rev-parse", &format!("{}^", c.commit)])),
                    status: status.into(),
                    landed_at: match part {
                        Some(p) => Some(p.at),
                        None if committed => landing.as_ref().and_then(|l| l.at).or(t.ended_rev),
                        None => None,
                    },
                    x: match part {
                        Some(p) => p.x.clone(),
                        None if committed => landing.as_ref().map(|l| l.x.clone()),
                        None => None,
                    },
                    result: match part {
                        Some(_) => None,
                        None if committed => landing.as_ref().and_then(|l| l.result.clone()),
                        None => None,
                    },
                },
            );
        }
    }
    Ok(CheckpointIndex { by_call, info, txns, landings })
}

impl CheckpointIndex {
    fn key_of(&self, c: &CallRef) -> Option<String> {
        self.by_call.get(&c.call_id).cloned()
    }

    fn apply_status(&self, g: &mut TxnGroup) {
        let Some(cp) = self.info.get(&g.key) else { return };
        g.status = match cp.status.as_str() {
            "committed" => "committed",
            "aborted" => "aborted",
            _ => "open",
        };
        g.commit_rev = if cp.status == "committed" { cp.landed_at } else { None };
    }

    fn committed_units(&self, db: &Db, repo: &HistoryRepo, groups: &[TxnGroup], policy: &str) -> Result<Vec<Unit>> {
        let mut out = vec![];
        if policy == "checkpoint" {
            for g in groups {
                let Some(cp) = self.info.get(&g.key) else { continue };
                if let (true, Some(commit), Some(parent), Some(x)) = (cp.status == "committed", &cp.commit, &cp.parent, &cp.x) {
                    out.push(Unit { txn: cp.txn.clone(), from: parent.clone(), to: commit.clone(), x: x.clone(), landed_at: cp.landed_at, result: cp.result.clone() });
                }
            }
            return Ok(out);
        }
        let ids: HashSet<i64> = groups.iter().filter(|g| g.status == "committed").flat_map(|g| g.branch_txns.iter().copied()).collect();
        for t in &self.txns {
            if !ids.contains(&t.id) || t.status != "committed" {
                continue;
            }
            let change = txn_change(db, &repo.cwd, t, &repo.target_tip)?;
            let landing = self.landings.get(&t.id).cloned().flatten();
            let (Some(change), Some(landing)) = (change, landing) else { continue };
            let To::Commit(to) = change.to else { continue };
            out.push(Unit { txn: t.clone(), from: change.from, to, x: landing.x, landed_at: landing.at, result: landing.result });
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn group(key: &str, calls: &[i64], wt: &str, status: &'static str, commit_rev: Option<i64>, first_rev: i64) -> TxnGroup {
        TxnGroup {
            key: key.into(),
            calls: calls
                .iter()
                .map(|c| CallRef {
                    call_id: *c,
                    session_id: None,
                    root_session: None,
                    branch_txn: None,
                    workspace: Some(wt.into()),
                    branch: None,
                    head: None,
                    prompt_id: None,
                    ts: first_rev,
                    rev: first_rev,
                })
                .collect(),
            workspace: Some(wt.into()),
            branch: None,
            first_ts: first_rev,
            last_ts: first_rev,
            first_rev,
            last_rev: first_rev,
            status,
            commit_rev,
            branch_txns: vec![],
        }
    }

    fn op(id: i64, call: i64, mode: &str, path: &str, vb: Option<&str>, va: Option<&str>, ts: i64) -> Op {
        Op {
            access_id: id,
            call_id: call,
            mode: mode.into(),
            path: path.into(),
            workspace: None,
            start: None,
            end: None,
            v_before: vb.map(String::from),
            v_after: va.map(String::from),
            ts,
            head: None,
        }
    }

    #[test]
    fn classifies_cycles() {
        assert_eq!(classify(&[EdgeKind::Ww, EdgeKind::Ww]), "G0");
        assert_eq!(classify(&[EdgeKind::Ww, EdgeKind::Wr]), "G1c");
        assert_eq!(classify(&[EdgeKind::Rw, EdgeKind::Wr]), "G-single");
        assert_eq!(classify(&[EdgeKind::Rw, EdgeKind::Rw]), "G2");
    }

    #[test]
    fn write_skew_is_a_g2_cycle() {
        // T1 reads x (v0) and writes y; T2 reads y (v0) and writes x: two anti-dependencies.
        let groups = vec![group("a", &[1], "/wa", "committed", Some(10), 1), group("b", &[2], "/wb", "committed", Some(11), 2)];
        let mut ops = HashMap::new();
        ops.insert(1, vec![op(1, 1, "read", "x", Some("x0"), None, 1), op(2, 1, "write", "y", Some("y0"), Some("y1"), 1)]);
        ops.insert(2, vec![op(3, 2, "read", "y", Some("y0"), None, 2), op(4, 2, "write", "x", Some("x0"), Some("x1"), 2)]);
        let mut dropped = 0;
        let edges = build_graph(&groups, &ops, "file", None, &mut dropped);
        assert_eq!(edges.iter().filter(|e| e.kind == EdgeKind::Rw).count(), 2);
        let (cycles, truncated) = find_cycles(&groups, &edges, 200);
        assert!(!truncated);
        assert_eq!(cycles.len(), 1);
        assert_eq!(cycles[0].class, "G2");
    }

    #[test]
    fn concurrent_insertions_are_no_ww_at_range_granularity() {
        let groups = vec![group("a", &[1], "/wa", "open", None, 1), group("b", &[2], "/wb", "open", None, 2)];
        let mut ops = HashMap::new();
        let mut w1 = op(1, 1, "write", "f", Some("v0"), Some("v1"), 1);
        w1.start = Some(5);
        w1.end = Some(4);
        let mut w2 = op(2, 2, "write", "f", Some("v0"), Some("v2"), 2);
        w2.start = Some(5);
        w2.end = Some(4);
        ops.insert(1, vec![w1]);
        ops.insert(2, vec![w2]);
        let mut d = 0;
        assert!(build_graph(&groups, &ops, "range", None, &mut d).is_empty());
        let e = build_graph(&groups, &ops, "file", None, &mut d);
        assert_eq!(e.len(), 1);
        assert!(e[0].tentative);
    }

    #[test]
    fn a_no_op_write_overwrites_nothing() {
        let groups = vec![group("a", &[1], "/wa", "committed", Some(5), 1), group("b", &[2], "/wb", "committed", Some(6), 2)];
        let mut ops = HashMap::new();
        ops.insert(1, vec![op(1, 1, "write", "f", Some("v0"), Some("v0"), 1)]);
        ops.insert(2, vec![op(2, 2, "write", "f", Some("v0"), Some("v2"), 2)]);
        let mut d = 0;
        assert!(build_graph(&groups, &ops, "file", None, &mut d).is_empty());
    }
}
