//! Edges (spec/board.md §2.5): typed links between any two items, `Link`, `Unlink` and `Edges`. Edges are core (§1.5):
//! any item may be linked to any other. Which types block, and so readiness, the refusal of cycles and of blocking
//! edges into finished work, is a part's (`Part::edge_blocking`, `before_link`, `check_new_edge`,
//! `before_unlink`, `edge_changed`).
//!
//! # Records
//!
//! | Table | Key after the scope | Value |
//! |---|---|---|
//! | `board.edge` | `<edge id>` | the edge |
//! | `board.edge.in` | `<to>|<type>|<from>` | the edge (one per `(from, to, type)`) |
//! | `board.edge.out` | `<from>|<type>|<to>` | the edge |
//!
//! An edge end is an item id of this board, or an external reference (anything with a `:`, such as
//! `mascc://org/project/other#<id>`), which the board cannot resolve.

use crate::access::Caller;
use crate::error::{BoardError, Result};
use crate::events::types;
use crate::items::WriteOptions;
use crate::model::Actor;
use crate::store::{get_json, scan_json, Ctx, Header, Idem, Outcome, Rd};
use crate::Board;
use mascc_identity::Verb;
use serde::{Deserialize, Serialize};

pub(crate) const EDGE: &str = "board.edge";
pub(crate) const EDGE_IN: &str = "board.edge.in";
pub(crate) const EDGE_OUT: &str = "board.edge.out";

/// The edge types of §2.5. The set is open: a type the board does not know is an annotation.
pub struct EdgeType;

impl EdgeType {
    /// `to_item` cannot start before `from_item` is done.
    pub const BLOCKS: &'static str = "blocks";
    /// `from_item` is the parent of `to_item`.
    pub const PARENT: &'static str = "parent";
    pub const DISCOVERED_FROM: &'static str = "discovered-from";
    pub const DUPLICATES: &'static str = "duplicates";
    pub const SUPERSEDES: &'static str = "supersedes";
    pub const RELATED: &'static str = "related";
    pub const VALIDATES: &'static str = "validates";
}

/// An edge (§2.5).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Edge {
    pub id: String,
    pub from_item: String,
    pub to_item: String,
    #[serde(rename = "type")]
    pub edge_type: String,
    /// Whether it affects readiness (from the type, as the parts say).
    pub blocking: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<serde_json::Value>,
    pub author: Actor,
    pub revision: u64,
}

/// The answer of `Unlink`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Unlinked {
    pub edge: Edge,
    /// Items the removal made ready (the parts', `Part::edge_changed` in `part.rs`).
    pub readied: Vec<String>,
}

/// Which edge `Unlink` removes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UnlinkBy {
    Id(String),
    Ends { from_item: String, to_item: String, edge_type: String },
}

/// An end the board cannot resolve: a reference to another board, or anything else with a `:`.
pub(crate) fn is_external(id: &str) -> bool {
    id.contains(':')
}

pub(crate) fn check_end(what: &str, id: &str) -> Result<()> {
    if id.is_empty() || id.contains('|') || id.len() > 512 {
        return Err(BoardError::field(format!("{what}: an item id or an external reference, without '|'")));
    }
    Ok(())
}

pub(crate) fn check_edge_type(t: &str) -> Result<()> {
    let b = t.as_bytes();
    let ok = !b.is_empty() && t.len() <= 64 && (b[0].is_ascii_lowercase() || b[0].is_ascii_digit()) && b.iter().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'.' | b'_' | b'-'));
    if !ok {
        return Err(BoardError::field(format!("type {t:?}: [a-z0-9][a-z0-9._-]*, at most 64 bytes")));
    }
    Ok(())
}

/// Whether edges of a type block, as the parts of this build say.
pub(crate) fn blocking(edge_type: &str) -> bool {
    crate::part::all().iter().any(|p| p.edge_blocking(edge_type))
}

fn idem(op: &str, opts: &WriteOptions, req: &impl Serialize) -> Option<Idem> {
    opts.idempotency_key.as_ref().map(|k| Idem { key: k.clone(), digest: crate::store::digest(op, &(req, opts)) })
}

impl Board {
    fn edges_under(&self, rd: &mut dyn Rd, table: &str, id: &str) -> Result<Vec<Edge>> {
        Ok(scan_json::<Edge>(rd, table, &self.prefix(&[id]))?.into_iter().map(|(_, e)| e).collect())
    }

    pub(crate) fn edges_into(&self, rd: &mut dyn Rd, id: &str) -> Result<Vec<Edge>> {
        self.edges_under(rd, EDGE_IN, id)
    }

    pub(crate) fn edges_out_of(&self, rd: &mut dyn Rd, id: &str) -> Result<Vec<Edge>> {
        self.edges_under(rd, EDGE_OUT, id)
    }

    /// Add an edge in this write: (the edge, whether it was there already). Checks the ends and the parts' vetoes;
    /// what the edge changes (readiness) is the caller's to refresh.
    pub(crate) fn add_edge(&self, ctx: &mut Ctx, from: &str, to: &str, ty: &str, data: Option<serde_json::Value>) -> Result<(Edge, bool)> {
        check_end("from_item", from)?;
        check_end("to_item", to)?;
        check_edge_type(ty)?;
        if is_external(to) {
            return Err(BoardError::field("to_item: an item of this board"));
        }
        let target = self.load(ctx, to)?;
        if !is_external(from) {
            self.load(ctx, from)?;
        }
        let blocking = blocking(ty);
        crate::part::each(|p| p.before_link(&target.item, ty, blocking))?;
        let in_key = self.key(&[to, ty, from]);
        if let Some(e) = get_json::<Edge>(ctx, EDGE_IN, &in_key)? {
            return Ok((e, true));
        }
        crate::part::each(|p| p.check_new_edge(ctx, from, to, ty, blocking))?;
        let e = Edge {
            id: crate::ids::new_id(ctx.now_ms()),
            from_item: from.to_string(),
            to_item: to.to_string(),
            edge_type: ty.to_string(),
            blocking,
            data,
            author: ctx.caller.actor(),
            revision: ctx.revision(),
        };
        ctx.put(EDGE, &self.key(&[&e.id]), &e)?;
        ctx.put(EDGE_IN, &in_key, &e)?;
        ctx.put(EDGE_OUT, &self.key(&[from, ty, to]), &e)?;
        ctx.emit(types::EDGE_ADDED, Some(&e.id), Some(&target.item.channel), Some(&target.item.thread), None, serde_json::json!({ "edge": e }))?;
        Ok((e, false))
    }

    fn remove_edge(&self, ctx: &mut Ctx, e: &Edge) -> Result<()> {
        ctx.delete(EDGE, &self.key(&[&e.id]))?;
        ctx.delete(EDGE_IN, &self.key(&[&e.to_item, &e.edge_type, &e.from_item]))?;
        ctx.delete(EDGE_OUT, &self.key(&[&e.from_item, &e.edge_type, &e.to_item]))?;
        let target = self.load(ctx, &e.to_item)?;
        ctx.emit(types::EDGE_REMOVED, Some(&e.id), Some(&target.item.channel), Some(&target.item.thread), None, serde_json::json!({ "edge": e }))?;
        Ok(())
    }

    /// What the parts do after an edge was added or removed: the items it made ready.
    fn edge_changed(&self, ctx: &mut Ctx, e: &Edge) -> Result<Vec<String>> {
        let mut readied = vec![];
        for p in crate::part::all() {
            readied.extend(p.edge_changed(ctx, e)?);
        }
        Ok(readied)
    }

    /// Add an edge (§2.5, `Link`; `mascc task depend B --on A` is a `blocks` edge from A to B). Adding an edge that
    /// exists is a no-op (`existed`). Needs `post` on `to_item`'s channel. The parts refuse some (a blocking edge
    /// that closes a cycle, `cycle` with the path; a blocking edge into a terminal task, `terminal`).
    pub fn link(&self, caller: &Caller, from: &str, to: &str, edge_type: &str, data: Option<serde_json::Value>, opts: &WriteOptions) -> Result<((Edge, bool), Header)> {
        check_end("from_item", from)?;
        check_end("to_item", to)?;
        check_edge_type(edge_type)?;
        self.write(caller, idem("link", opts, &(from, to, edge_type, &data)), |ctx| {
            let (from, to) = (&self.resolve_id(ctx, caller, from)?, &self.resolve_id(ctx, caller, to)?);
            let target = self.load(ctx, to)?;
            self.check(ctx, caller, Some(&target.item.channel), Verb::Post)?;
            let (e, existed) = self.add_edge(ctx, from, to, edge_type, data.clone())?;
            if existed {
                return Ok(Outcome::Unchanged((e, true)));
            }
            self.edge_changed(ctx, &e)?;
            Ok(Outcome::Changed((e, false)))
        })
    }

    /// Remove an edge, by its id or by its ends and type (§2.5, `Unlink`). Needs `post` on `to_item`'s channel. The
    /// parts may keep it (a blocking edge into a terminal task stays, `terminal`).
    pub fn unlink(&self, caller: &Caller, which: &UnlinkBy) -> Result<(Unlinked, Header)> {
        self.write(caller, None, |ctx| {
            let e = match which {
                UnlinkBy::Id(id) => {
                    check_end("edge", id)?;
                    get_json::<Edge>(ctx, EDGE, &self.key(&[id]))?.ok_or_else(|| BoardError::not_found("item", format!("no edge {id}")))?
                }
                UnlinkBy::Ends { from_item, to_item, edge_type } => {
                    check_end("from_item", from_item)?;
                    check_end("to_item", to_item)?;
                    check_edge_type(edge_type)?;
                    let (from_item, to_item) = (&self.resolve_id(ctx, caller, from_item)?, &self.resolve_id(ctx, caller, to_item)?);
                    get_json::<Edge>(ctx, EDGE_IN, &self.key(&[to_item, edge_type, from_item]))?
                        .ok_or_else(|| BoardError::not_found("item", format!("no {edge_type} edge from {from_item} to {to_item}")))?
                }
            };
            let target = self.load(ctx, &e.to_item)?;
            self.check(ctx, caller, Some(&target.item.channel), Verb::Post)?;
            crate::part::each(|p| p.before_unlink(&target.item, &e))?;
            self.remove_edge(ctx, &e)?;
            let readied = self.edge_changed(ctx, &e)?;
            Ok(Outcome::Changed(Unlinked { edge: e, readied }))
        })
    }

    /// The edges into and out of an item (needs `read` on its channel).
    pub fn edges(&self, caller: &Caller, id: &str) -> Result<(Vec<Edge>, Vec<Edge>, Header)> {
        let ((into, out), snap) = self
            .snapshot(|rd| {
                let id = &self.resolve_id(rd, caller, id)?;
                let s = self.load(rd, id)?;
                self.check(rd, caller, Some(&s.item.channel), Verb::Read)?;
                Ok((self.edges_into(rd, id)?, self.edges_out_of(rd, id)?))
            })
            .map_err(|e| self.fail(e))?;
        self.inner.count_read();
        Ok((into, out, Header { revision: snap.head, cursor: self.cursor_of(&snap), replayed: false }))
    }
}
