//! What a post does to inboxes, in its write transaction (§7.1–§7.5, §7.7): the chain and the duplicate rule before
//! the item is stored; after it, agreement, `input_required` cleared by an answer, mentions, and a wake per
//! addressee, coalesced, debounced and braked.

use super::*;
use crate::model::{kinds, message_kinds, Tier};
use crate::part::Origin;
use crate::store::{StoredItem, ACTOR};
use mascc_identity::Principal;

/// An agent's item's place in a chain of wakes.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct Chain {
    pub hops: i32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
}

/// The newest item that woke an actor in a thread.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct LastWake {
    item: String,
    hops: i32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    origin: Option<String>,
    at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct DupRec {
    item: String,
    at: i64,
}

/// The author of the board's own items, at the `observed` tier: the notices that tell an owner of a brake (§7.7), or
/// of a prerequisite that will never be done, or of a task failed at its attempts cap (§5, §6).
pub fn board_actor() -> Actor {
    Actor::of(Principal::service("mascc-board").expect("a valid service name"))
}

/// A notice from the board itself ([`board_actor`], the `observed` tier, kind `note`): a reply in `root`'s thread, not
/// yet stored. Whoever posts it wakes its addressees ([`wake_for`], urgent).
pub(crate) fn board_item(ctx: &Ctx, root: &StoredItem, to: Vec<Actor>, text: String, refs: Vec<crate::Ref>) -> Item {
    let mut item = Item::message(crate::ids::new_id(ctx.now_ms()), &root.item.channel, Some(&root.item.thread), Some(&root.item.id), board_actor(), Tier::Observed, message_kinds::NOTE, ctx.revision(), ctx.now_ms());
    item.to = to;
    item.text = text;
    item.refs = refs;
    item
}

/// Items that never count towards a brake, are never deferred and never dropped as identical: people's, and the
/// board's own notices.
fn exempt(item: &Item) -> bool {
    item.tier == Tier::Person || item.author == board_actor()
}

/// What makes two items identical (§7.7): the author, the channel, the place (the item replied to, which names the
/// thread too; none for a root), the kind, the text, the addressees and the data blocks.
fn dup_key(item: &Item) -> String {
    let mut to: Vec<String> = item.to.iter().map(actor_key).collect();
    to.sort();
    to.dedup();
    crate::store::digest("dup", &(actor_key(&item.author), &item.channel, &item.reply_to, &item.message_kind, &item.text, to, &item.data))
}

/// Whether a part takes a thread's root as an originating item (§7.7).
fn origin_of(root: &Item) -> Option<Origin> {
    crate::part::all().iter().find_map(|p| p.origin(root))
}

/// The originating item a thread belongs to: its root, if a part takes the root as one.
fn thread_origin(ctx: &mut Ctx, item: &Item, parent: Option<&Item>) -> Result<Option<String>> {
    if item.is_root() {
        return Ok(None);
    }
    let root = match parent {
        Some(p) if p.is_root() => p.clone(),
        _ => ctx.board.load(ctx, &item.thread)?.item,
    };
    Ok(origin_of(&root).map(|_| root.id))
}

/// Who a direct channel's member name is: an actor known to the project with that name, else `profile.person` or
/// `person` (locally, every agent is a profile of the one person, §9.2).
fn member_actor(ctx: &mut Ctx, name: &str) -> Result<Actor> {
    let prefix = ctx.board.project_key(&[]) + "|";
    for (k, _) in scan_json::<i64>(ctx, ACTOR, &prefix)? {
        let rest = &k[prefix.len()..];
        let (p, prof) = rest.rsplit_once('|').unwrap_or((rest, ""));
        let Ok(principal) = p.parse::<Principal>() else { continue };
        let a = match prof {
            "" => Actor::of(principal),
            pr => match mascc_identity::ProfileName::new(pr) {
                Ok(pn) => Actor::via(principal, pn),
                Err(_) => continue,
            },
        };
        if a.member_name() == name {
            return Ok(a);
        }
    }
    let guess = match name.split_once('.') {
        Some((prof, person)) => mascc_identity::ProfileName::new(prof).ok().zip(Principal::person(person).ok()).map(|(pn, p)| Actor::via(p, pn)),
        None => None,
    };
    match guess.or_else(|| Principal::person(name).ok().map(Actor::of)) {
        Some(a) => Ok(a),
        None => Err(BoardError::invalid("channel", format!("the direct channel's member {name:?} is no actor"))),
    }
}

/// Before an item is stored, in the post's transaction: address a direct channel's members, mark a request whose
/// replies set a status `open`,
/// drop an identical item (the first one is returned), and set `hops` from the chain (§7.3, §7.7).
pub(crate) fn before_post(ctx: &mut Ctx, item: &mut Item, parent: Option<&Item>, caused_by: Option<&str>) -> Result<Option<Item>> {
    if let Some(members) = crate::channel::direct_members(&item.channel) {
        for m in members {
            if m == item.author.member_name() {
                continue;
            }
            let a = member_actor(ctx, &m)?;
            if !item.to.contains(&a) {
                item.to.push(a);
            }
        }
    }
    if item.kind == kinds::MESSAGE && request_of(&ctx.board.inner.config.inbox.requests, item.message_kind.as_deref()).is_some_and(Request::has_status) {
        item.proposal_status = Some("open".to_string());
    }
    if exempt(item) {
        item.hops = 0;
        return Ok(None);
    }
    let board = ctx.board;
    let s = &board.inner.config.inbox;
    let now = ctx.now_ms();
    let dk = board.key(&[&dup_key(item)]);
    if let Some(d) = get_json::<DupRec>(ctx, DUP, &dk)? {
        if now - d.at < s.duplicate_window_ms {
            let first = board.load(ctx, &d.item)?;
            if !first.item.deleted {
                return Ok(Some(first.item));
            }
        }
    }
    ctx.put(DUP, &dk, &DupRec { item: item.id.clone(), at: now })?;
    let cause: Option<(i32, Option<String>)> = match caused_by {
        Some(c) => {
            let caller = ctx.caller;
            let c = &board.resolve_id(ctx, caller, c)?;
            let ci = board.load(ctx, c)?.item;
            let ch = get_json::<Chain>(ctx, CHAIN, &board.key(&[c]))?;
            Some((ci.hops, ch.and_then(|c| c.origin)))
        }
        None => get_json::<LastWake>(ctx, WAKELAST, &board.key(&[&actor_key(&item.author), &item.thread]))?.filter(|l| now - l.at < HOUR_MS).map(|l| (l.hops, l.origin)),
    };
    item.hops = cause.as_ref().map(|c| c.0 + 1).unwrap_or(0);
    let mut origin = cause.and_then(|c| c.1);
    if origin.is_none() {
        origin = thread_origin(ctx, item, parent)?;
    }
    if origin.is_none() {
        origin = get_json::<String>(ctx, HELD, &board.key(&[&actor_key(&item.author)]))?;
    }
    ctx.put(CHAIN, &board.key(&[&item.id]), &Chain { hops: item.hops, origin })?;
    Ok(None)
}

/// After an item is stored, in the post's transaction (after the parts' hooks): agreement (§7.2), mentions (§7.3),
/// and a wake per addressee (§7.5, §7.7), by the registered requests (§7.1). The sender's outcome per addressee.
pub(crate) fn item_posted(ctx: &mut Ctx, item: &Item, parent: Option<&Item>) -> Result<Vec<Delivery>> {
    let board = ctx.board;
    let requests = &board.inner.config.inbox.requests;
    let kind = item.message_kind.as_deref();
    let request = if item.kind == kinds::MESSAGE { request_of(requests, kind) } else { None };
    // The request this item replies to, when it is one of its replies.
    let answered = parent.and_then(|p| request_of(requests, p.message_kind.as_deref()).filter(|r| kind.is_some_and(|k| r.reply(k).is_some())).map(|r| (p, r)));
    if let Some((p, r)) = answered {
        if let Some(status) = kind.and_then(|k| r.reply(k)).and_then(|x| x.status.as_deref()) {
            agree(ctx, item, p, status)?;
        }
    }
    let stored = board.load(ctx, &item.id)?;
    let mut addressees: Vec<Actor> = vec![];
    for a in &item.to {
        if *a != item.author && !addressees.contains(a) {
            addressees.push(a.clone());
        }
    }
    for a in &addressees {
        let k = board.key(&[&actor_key(a), &item.channel, &crate::store::num(stored.posted_seq)]);
        ctx.put(MENTION, &k, &item.id)?;
    }
    let person = item.tier == Tier::Person;
    let direct = crate::channel::direct_members(&item.channel).is_some();
    let mut targets: Vec<(Actor, Option<&str>)> = addressees
        .iter()
        .map(|a| {
            let r = if person {
                Some(reasons::PERSON)
            } else if let Some(q) = request {
                Some(q.kind.as_str())
            } else if direct {
                Some(reasons::DIRECT)
            } else {
                None
            };
            (a.clone(), r)
        })
        .collect();
    if let Some((p, _)) = answered {
        if p.author != item.author {
            let r = if person { reasons::PERSON } else { reasons::REPLY };
            match targets.iter_mut().find(|(a, _)| *a == p.author) {
                Some(t) if t.1.is_none() => t.1 = Some(r),
                Some(_) => {}
                None => targets.push((p.author.clone(), Some(r))),
            }
        }
    }
    let braked = !exempt(item);
    let chain = if braked { get_json::<Chain>(ctx, CHAIN, &board.key(&[&item.id]))?.unwrap_or_default() } else { Chain::default() };
    let mut out = vec![];
    for (a, reason) in targets {
        out.push(match reason {
            None => Delivery { actor: a, outcome: DeliveryOutcome::NotWaking, wake: None, brake: None, not_before: None },
            Some(r) => wake(ctx, WakeAsk { actor: &a, item, reason: r, chain: Some(&chain), braked, urgent: false, deferrable: request.is_some() })?,
        });
    }
    Ok(out)
}

/// §7.2: a reply with a status (`accept`, `reject`) from an addressee of the request (anyone but its author, if it
/// has none) sets the request's status. It permits nothing.
fn agree(ctx: &mut Ctx, reply: &Item, request: &Item, status: &str) -> Result<()> {
    if reply.author == request.author {
        return Ok(());
    }
    let counts = if request.to.is_empty() { true } else { request.addresses(&reply.author) };
    if !counts {
        return Ok(());
    }
    let board = ctx.board;
    let mut p = board.load(ctx, &request.id)?;
    if p.item.proposal_status.as_deref() == Some(status) {
        return Ok(());
    }
    p.item.proposal_status = Some(status.to_string());
    p.item.revision = ctx.revision();
    board.save_and_emit(ctx, &p, crate::events::types::ITEM_EDITED)
}

/// One wake to make, coalesce or brake.
struct WakeAsk<'a> {
    actor: &'a Actor,
    item: &'a Item,
    reason: &'a str,
    /// The item's chain, for a post (a reply the actor posts continues it); None: a part's request.
    chain: Option<&'a Chain>,
    /// Due at once, without the debounce, at priority 2 (a part's urgent request, the board's notices).
    urgent: bool,
    /// Over a brake, deferred rather than held: a request (§7.7).
    deferrable: bool,
    /// Whether the brakes apply: an agent's or a service's post (not a person's, not the board's own).
    braked: bool,
}

/// A counted brake that applies to one wake: its name, its window's record key, its limit.
struct Counted {
    name: &'static str,
    key: String,
    limit: u32,
}

/// The earliest time at or after `t` at which a wake may be counted in a window of an hour holding `times` without
/// any hour holding more than `limit` (`times` may hold future times: deferred wakes are counted when they fall due).
fn allowed_at(times: &[i64], limit: u32, t: i64) -> i64 {
    let limit = limit.max(1) as usize;
    let later: Vec<i64> = times.iter().copied().filter(|x| *x > t - HOUR_MS).collect();
    if later.len() < limit {
        return t;
    }
    let mut all = times.to_vec();
    all.sort_unstable();
    t.max(all[all.len() - limit] + HOUR_MS)
}

fn window(ctx: &mut Ctx, key: &str) -> Result<Vec<i64>> {
    let k = ctx.board.key(&[key]);
    Ok(get_json(ctx, WINDOW, &k)?.unwrap_or_default())
}

fn count_in(ctx: &mut Ctx, key: &str, at: i64) -> Result<()> {
    let now = ctx.now_ms();
    let mut w = window(ctx, key)?;
    w.retain(|x| *x > now - HOUR_MS);
    w.push(at);
    let k = ctx.board.key(&[key]);
    ctx.put(WINDOW, &k, &w)
}

/// Create or coalesce the wake of `ask.actor` in the item's thread, or brake it; the sender's outcome.
fn wake(ctx: &mut Ctx, ask: WakeAsk) -> Result<Delivery> {
    let board = ctx.board;
    let s = board.inner.config.inbox.clone();
    let now = ctx.now_ms();
    let item = ask.item;
    let ak = actor_key(ask.actor);
    let no_debounce = ask.urgent || ask.reason == reasons::PERSON;
    let priority = if no_debounce { 2 } else { 1 };
    let due = if no_debounce { now } else { item.created_at.max(now - s.debounce_ms) + s.debounce_ms };
    let open_key = board.key(&[&ak, &item.thread]);
    // The newest item that woke the actor here (made or joined its wake): a reply it posts continues this chain.
    let last_wake = |ctx: &mut Ctx| -> Result<()> {
        match ask.chain {
            Some(ch) => ctx.put(WAKELAST, &open_key, &LastWake { item: item.id.clone(), hops: item.hops, origin: ch.origin.clone(), at: now }),
            None => Ok(()),
        }
    };
    let delivery = |w: &Wake| {
        let outcome = match (&w.deferred_by, w.is_due(now)) {
            (Some(_), _) => DeliveryOutcome::Deferred,
            (None, true) => DeliveryOutcome::Woke,
            (None, false) => DeliveryOutcome::Debounced,
        };
        Delivery {
            actor: w.actor.clone(),
            outcome,
            wake: Some(w.id.clone()),
            brake: w.deferred_by.clone(),
            not_before: w.deferred_by.as_ref().map(|_| w.not_before),
        }
    };
    // Coalesce into the pending wake: no new wake, nothing counted.
    if let Some(id) = get_json::<String>(ctx, WAKEOPEN, &open_key)? {
        let wk = board.key(&[&ak, &id]);
        if let Some(mut w) = get_json::<Wake>(ctx, WAKE, &wk)? {
            w.count += 1;
            w.priority = w.priority.max(priority);
            if w.deferred_by.is_none() {
                w.not_before = w.not_before.min(due);
            } else if ask.reason == reasons::PERSON {
                // A person's item is never deferred: it makes the wake due now.
                w.not_before = now;
                w.deferred_by = None;
            }
            ctx.put(WAKE, &wk, &w)?;
            last_wake(ctx)?;
            return Ok(delivery(&w));
        }
    }
    let mut not_before = due;
    let mut deferred_by = None;
    let mut counted: Vec<Counted> = vec![];
    if let (Some(ch), true) = (ask.chain, ask.braked) {
        counted.push(Counted { name: brakes::ACTOR_HOUR, key: format!("{}|{ak}", brakes::ACTOR_HOUR), limit: s.wakes_per_actor_hour });
        counted.push(Counted { name: brakes::THREAD_HOUR, key: format!("{}|{}", brakes::THREAD_HOUR, item.thread), limit: s.wakes_per_thread_hour });
        if let Some(o) = &ch.origin {
            let (mut x, mut y) = (actor_key(&item.author), ak.clone());
            if x > y {
                std::mem::swap(&mut x, &mut y);
            }
            counted.push(Counted { name: brakes::PAIR_TASK, key: format!("{}|{o}|{x}|{y}", brakes::PAIR_TASK), limit: s.wakes_per_pair_task });
        }
        let mut hits: Vec<(&'static str, i64)> = vec![];
        if ch.hops > s.max_hops {
            hits.push((brakes::HOPS, item.created_at + HOUR_MS));
        }
        let mut windows = vec![];
        for c in &counted {
            let w = window(ctx, &c.key)?;
            let at = allowed_at(&w, c.limit, now);
            if at > now {
                hits.push((c.name, at));
            }
            windows.push(w);
        }
        if !hits.is_empty() {
            let deferrable = ask.deferrable;
            // When every brake allows it: the latest of their times, until none moves it further.
            let mut t = hits.iter().map(|h| h.1).max().expect("a hit").max(due);
            loop {
                let next = counted.iter().zip(&windows).map(|(c, w)| allowed_at(w, c.limit, t)).max().unwrap_or(t).max(t);
                if next == t {
                    break;
                }
                t = next;
            }
            let brake = hits.iter().max_by_key(|h| h.1).expect("a hit").0;
            for (name, _) in &hits {
                notify(ctx, item, ch, name, ask.actor)?;
            }
            if !deferrable {
                return Ok(Delivery { actor: ask.actor.clone(), outcome: DeliveryOutcome::Held, wake: None, brake: Some(brake.to_string()), not_before: Some(t) });
            }
            not_before = t;
            deferred_by = Some(brake.to_string());
            ctx.meter(crate::meter::WAKES_DEFERRED, 1);
        }
    }
    let w = Wake {
        id: crate::ids::new_id(now),
        actor: ask.actor.clone(),
        thread: item.thread.clone(),
        channel: item.channel.clone(),
        reason: ask.reason.to_string(),
        first_item: item.id.clone(),
        priority,
        not_before,
        count: 1,
        created_at: now,
        deferred_by,
        acked_at: None,
    };
    for c in &counted {
        count_in(ctx, &c.key, if w.deferred_by.is_some() { w.not_before } else { now })?;
    }
    ctx.put(WAKE, &board.key(&[&ak, &w.id]), &w)?;
    ctx.put(WAKEOPEN, &open_key, &w.id)?;
    last_wake(ctx)?;
    ctx.emit(types::WAKE_CREATED, Some(&w.id), Some(&w.channel), Some(&w.thread), Some(ask.actor), serde_json::to_value(&w).expect("wakes serialise"))?;
    ctx.meter(crate::meter::WAKES_CREATED, 1);
    Ok(delivery(&w))
}

/// §7.7: tell the owner of the originating item (else the board's managers) of a brake, once per brake and hour, with
/// a notice at the `observed` tier in the originating item's thread (else the braked item's), waking them at once
/// (reason `observed`).
fn notify(ctx: &mut Ctx, item: &Item, chain: &Chain, brake: &str, addressee: &Actor) -> Result<()> {
    let board = ctx.board;
    let now = ctx.now_ms();
    let origin = match &chain.origin {
        Some(o) => board.load(ctx, o).ok().and_then(|s| origin_of(&s.item).map(|og| (s, og))),
        None => None,
    };
    let recipients: Vec<Actor> = match origin.as_ref().and_then(|(_, og)| og.owner.clone()) {
        Some(owner) => vec![owner],
        None => board.inner.config.inbox.notify.clone(),
    };
    let root = match origin {
        Some((o, _)) => o,
        None => board.load(ctx, &item.thread)?,
    };
    for r in recipients {
        let nk = board.key(&[&actor_key(&r), brake]);
        if get_json::<i64>(ctx, NOTICE, &nk)?.is_some_and(|at| now - at < HOUR_MS) {
            continue;
        }
        ctx.put(NOTICE, &nk, &now)?;
        let text = format!(
            "The brake {brake} stopped a wake: {} to {addressee} in thread {} (item {}, hops {}). The item is stored; a request (an ask, a proposal) is deferred until the brake allows it, anything else waits for the next digest. You are told once per brake and hour.",
            item.author, item.thread, item.id, item.hops
        );
        let mut notice = board_item(ctx, &root, vec![r.clone()], text, vec![crate::Ref::item(item.id.clone())]);
        notice.title = format!("brake {brake}");
        notice.labels = BTreeMap::from([("mascc.brake".to_string(), brake.to_string())]);
        let notice = board.insert(ctx, notice, Some(&root))?.item;
        wake_for(ctx, &r, &notice, reasons::OBSERVED, true, false)?;
    }
    Ok(())
}

/// A part's inbox request (§7.5): wake `actor` about `item` (in its thread) with the part's `reason`; `urgent`: due at
/// once, else debounced. Not braked (no post), coalesced with the actor's pending wake in the thread. Like every
/// wake, it leaves the item's author out (`not-waking`) when `skip_author` is set and the actor wrote it.
pub(crate) fn wake_for(ctx: &mut Ctx, actor: &Actor, item: &Item, reason: &'static str, urgent: bool, skip_author: bool) -> Result<Delivery> {
    if skip_author && item.author == *actor {
        return Ok(Delivery { actor: actor.clone(), outcome: DeliveryOutcome::NotWaking, wake: None, brake: None, not_before: None });
    }
    wake(ctx, WakeAsk { actor, item, reason, chain: None, braked: false, urgent, deferrable: true })
}
