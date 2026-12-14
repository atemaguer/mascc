//! Callers, trust tiers and grants (spec/board.md §3.2, §9.1–§9.4), through mascc-identity.
//!
//! Every call takes a [`Caller`]: a principal, an optional profile, and optionally the capabilities its credential
//! carries (a token's map, already intersected with its key's). A call on a channel is allowed when all hold:
//!
//! 1. in a direct channel (§2.2, §9.3), the caller is one of its members and the verb is `read`, `post` or `label`;
//!    the grants are not consulted there at all, so nobody else has any verb, `manage` and the default included;
//! 2. elsewhere, the board's grants allow the verb ([`mascc_identity::Grants`]: the most specific pattern decides,
//!    then the closer subject; a profile's own grants only narrow, and a profile that has grants but none matching
//!    the channel has no verb there);
//! 3. the caller's capabilities, if it has any, allow it too;
//! 4. the caller's boards, if its credential names any (a token limited to boards, §9.6), include this board.
//!
//! **The implicit grant.** A board has an implicit grant to everyone on `*` ([`crate::BoardConfig::implicit_grant`]:
//! every verb locally; a view of the board may decide with another, [`crate::Board::with_implicit_grant`]), reported as
//! `default`. It stays when other grants are set, so making one channel private
//! (everyone: no verbs on it; its members: theirs) closes that channel only. A stored grant to everyone on `*`
//! replaces it; deleting that grant brings it back. A hosted board sets it to no verbs.
//!
//! Calls on the board as a whole (registering schemas, grants, metering, `ExplainGrant`) and events with no channel
//! are checked against the grants on `*` alone. Grant patterns under `direct/` are refused (`invalid` reason `field`).

use crate::channel;
use crate::error::{BoardError, Code, Result};
use crate::model::{Actor, Tier};
use crate::store::{get_json, Ctx, Idem, Outcome, Rd, Header, GRANTS};
use crate::Board;
use mascc_identity::{Basis, BoardName, Capabilities, Layer, Channel, Fallback, Grant, Grants, Pattern, Principal, ProfileName, Subject, Verb, Verbs, Who};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

/// Who calls, as the transport established it (the local socket's OS user; a verified token).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Caller {
    pub principal: Principal,
    /// The profile it writes under (§9.1); the profile only narrows the principal's access.
    pub profile: Option<ProfileName>,
    /// The credential's capabilities (§9.2). None: the credential sets no limit (the local socket).
    pub capabilities: Option<Capabilities>,
    /// The boards of the project its credential is limited to (a token's `brd`, §9.6). None: every board.
    pub boards: Option<BTreeSet<BoardName>>,
}

impl Caller {
    pub fn new(principal: Principal) -> Caller {
        Caller { principal, profile: None, capabilities: None, boards: None }
    }

    /// A person by name, without a profile (writes at the `person` tier). Panics on an invalid name.
    pub fn person(name: &str) -> Caller {
        Caller::new(Principal::person(name).expect("a valid person name"))
    }

    /// An agent: `profile via <principal>` (writes at the `agent` tier). Panics on an invalid name.
    pub fn agent(principal: &Principal, profile: &str) -> Caller {
        Caller { principal: principal.clone(), profile: Some(ProfileName::new(profile).expect("a valid profile name")), capabilities: None, boards: None }
    }

    pub fn with_capabilities(mut self, caps: Capabilities) -> Caller {
        self.capabilities = Some(caps);
        self
    }

    /// Limit the caller to these boards (a token's `brd`).
    pub fn with_boards(mut self, boards: impl IntoIterator<Item = BoardName>) -> Caller {
        self.boards = Some(boards.into_iter().collect());
        self
    }

    /// Whether its credential lets it use the board `name` (§9.6): always, unless it is limited to other boards.
    pub fn may_use_board(&self, name: &str) -> bool {
        self.boards.as_ref().is_none_or(|bs| bs.iter().any(|b| b.as_str() == name))
    }

    /// The boards it is limited to, for people: `wb-1, wb-2`.
    fn boards_text(&self) -> String {
        self.boards.iter().flatten().map(BoardName::as_str).collect::<Vec<_>>().join(", ")
    }

    pub fn actor(&self) -> Actor {
        Actor { principal: self.principal.clone(), profile: self.profile.clone() }
    }
}

/// A grant as listed: stored, or the board's implicit one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GrantEntry {
    pub grant: Grant,
    pub implicit: bool,
}

/// Whether a call would be allowed, and why (`ExplainGrant`, §9.3).
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Explanation {
    pub allowed: bool,
    /// What decided, for people: a grant, the default, the direct channel's members, the capabilities.
    pub decided_by: String,
    /// Every step, in order.
    pub steps: Vec<String>,
    /// What decided, as the wire names it (`ExplainGrant`'s `decided_by`, §9.3): a stored grant's id
    /// ([`grant_id`]), [`DECIDED_BY_DEFAULT`] (the implicit grant), [`DECIDED_BY_DIRECT`] (a direct channel's
    /// membership) or [`DECIDED_BY_TOKEN`] (the caller's capabilities). Where no grant matched at all (a closed
    /// board, a profile whose grants miss the channel), `default`: the implicit grant, of no verbs there, decided.
    pub decided_id: String,
    /// The stored grant that decided, when one did.
    pub grant: Option<Grant>,
}

/// A stored grant's id: opaque, the same for the same subject and pattern (a grant is replaced by one of the same
/// subject and pattern), so a client can name it to delete it.
pub fn grant_id(g: &Grant) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in format!("{}|{}", g.subject, g.pattern).bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("gr_{h:016x}")
}

/// The channel that stands for "the board as a whole" in a check against the grants on `*`. Not a board channel
/// (a segment may not start with `_`), so no grant on a real channel can match it.
const BOARD_WIDE: &str = "_board";

/// A channel no board channel is, for grants that must match nothing.
const UNMATCHED: &str = "_unmatched";

/// `decided_by` when the board's implicit grant decided (§9.3).
pub const DECIDED_BY_DEFAULT: &str = "default";
/// `decided_by` in a direct channel, which its members' membership alone decides (§2.2, §9.3).
pub const DECIDED_BY_DIRECT: &str = "direct";
/// `decided_by` when the caller's capabilities (a token's) refused what the grants allowed, or its token is not for
/// the board.
pub const DECIDED_BY_TOKEN: &str = "token";

/// Refuse a caller whose credential is limited to other boards than `board` (§9.6): `forbidden` reason `board`,
/// decided by the token. Every call on a board is checked so, before anything else (§10.3).
pub fn check_board(caller: &Caller, board: &str) -> Result<()> {
    if caller.may_use_board(board) {
        return Ok(());
    }
    let only = caller.boards_text();
    let decided_by = format!("the caller's token, which is for the boards {only} only");
    Err(BoardError::new(Code::Forbidden, Some("board"), format!("{} may not use the board {board}: its token is for the boards {only} only", caller.actor())).with(|d| {
        d.decided_by = Some(decided_by);
        d.decided_by_id = Some(DECIDED_BY_TOKEN.to_string());
        d.next = Some(format!("Connect to one of the boards {only}, or use a token minted for the board {board} (mascc board token --board {board})."));
    }))
}

/// The board's grants as a check reads them: the stored ones and, unless a stored grant to everyone on `*` replaces
/// it, the implicit one.
#[derive(Debug, Clone)]
pub(crate) struct BoardGrants {
    pub grants: Grants,
    /// Whether the grant to everyone on `*` is the implicit one (`default`).
    pub implicit: bool,
}

/// What members of a direct channel may do there (§9.3).
fn direct_verbs() -> Verbs {
    Verbs::from(Verb::Read).or(Verb::Post.into()).or(Verb::Label.into())
}

impl Board {
    /// The trust tier of what `caller` writes (§3.2).
    pub fn tier_of(&self, caller: &Caller) -> Tier {
        if caller.profile.is_some() {
            return Tier::Agent;
        }
        match caller.principal.kind() {
            mascc_identity::Kind::Person => Tier::Person,
            mascc_identity::Kind::Service if self.inner.config.observers.contains(&caller.principal) => Tier::Observed,
            mascc_identity::Kind::Service => Tier::Agent,
        }
    }

    pub(crate) fn stored_grants(&self, rd: &mut dyn Rd) -> Result<Vec<Grant>> {
        Ok(get_json::<Vec<Grant>>(rd, GRANTS, &self.key(&[]))?.unwrap_or_default())
    }

    /// The grants that decide: the implicit grant, then the stored ones (which replace it if one is to everyone on `*`).
    pub(crate) fn grants(&self, rd: &mut dyn Rd) -> Result<BoardGrants> {
        let scope = self.scope().to_string();
        self.grants_of(rd, &scope)
    }

    /// The grants of the board whose scope (`<project>|<board>`) is `scope`, in this board's store and tenant.
    pub(crate) fn grants_of(&self, rd: &mut dyn Rd, scope: &str) -> Result<BoardGrants> {
        let a = &self.inner.config.address;
        let mut g = Grants::new(mascc_identity::Project::new(a.org.clone(), a.project.clone()), Fallback::Deny);
        g.set(Grant::new(Subject::Everyone, Pattern::Any, self.implicit_grant));
        let stored = get_json::<Vec<Grant>>(rd, GRANTS, scope)?.unwrap_or_default();
        let implicit = !stored.iter().any(|s| s.subject == Subject::Everyone && s.pattern == Pattern::Any);
        for s in stored {
            g.set(s);
        }
        Ok(BoardGrants { grants: g, implicit })
    }

    fn explain_with(&self, grants: &BoardGrants, caller: &Caller, channel: Option<&str>, verb: Verb) -> Explanation {
        let actor = caller.actor();
        let mut steps = vec![];
        let chan = match channel {
            Some(c) => Channel::new(c).expect("board channels are identity channels"),
            // The board as a whole: no grant pattern but `*` matches this name, so the grants on `*` alone decide
            // (and a profile's grants elsewhere still leave it without a verb here).
            None => Channel::new(BOARD_WIDE).expect("a valid channel"),
        };
        let (mut allowed, mut decided_by, mut decided_id, mut grant) = match channel.and_then(channel::direct_members) {
            Some(members) => {
                // A direct channel: its members' only, whatever the grants (§9.3).
                let me = actor.member_name();
                let c = channel.expect("a direct channel");
                let (ok, why) = if !members.contains(&me) {
                    (false, format!("{c} is a direct channel, and {me} is not one of its members"))
                } else if !direct_verbs().has(verb) {
                    (false, format!("in the direct channel {c}, members may read, post and label only"))
                } else {
                    (true, format!("{me} is a member of the direct channel {c}"))
                };
                steps.push(format!("direct  {:<5} {why}", if ok { "allow" } else { "deny" }));
                (ok, why, DECIDED_BY_DIRECT.to_string(), None)
            }
            None => {
                let id_actor = actor.identity();
                // A prefix `dev/` covers the channels under dev, not dev itself (§9.3); identity's subtree has its root.
                let mut narrowed = grants.grants.clone();
                if let Some(c) = channel {
                    for g in grants.grants.all().iter().filter(|g| matches!(&g.pattern, Pattern::Subtree(root) if root.as_str() == c)) {
                        narrowed.remove(&g.subject, &g.pattern);
                        // Kept on a channel nothing is (a segment never starts with `_`), so that a profile whose only
                        // grant here was the prefix still counts as having grants (and so no verb here).
                        narrowed.set(Grant::new(g.subject.clone(), Pattern::exact(&Channel::new(UNMATCHED).expect("a valid channel")), g.verbs));
                    }
                }
                let ex = narrowed.explain(Who::Actor(&id_actor), &chan, verb);
                for s in &ex.steps {
                    steps.push(format!("{:<7} {:<5} {}", s.layer.to_string(), if s.allowed { "allow" } else { "deny" }, s.basis));
                }
                // What decided: the step that denied, else the narrowest grant that allowed (the profile's, then the
                // principal's).
                let step = ex.decision.allowed.then(|| ex.steps.iter().find(|s| s.layer == Layer::Profile && matches!(s.basis, Basis::Grant(_)))).flatten();
                let basis = &step.unwrap_or(&ex.decision.decided_by).basis;
                let text = basis.to_string();
                match basis {
                    Basis::Grant(g) if grants.implicit && g.subject == Subject::Everyone && g.pattern == Pattern::Any => {
                        (ex.decision.allowed, "the board's implicit grant (default)".to_string(), DECIDED_BY_DEFAULT.to_string(), None)
                    }
                    Basis::Grant(g) => (ex.decision.allowed, text, grant_id(g), Some(g.clone())),
                    _ => (ex.decision.allowed, text, DECIDED_BY_DEFAULT.to_string(), None),
                }
            }
        };
        if let Some(caps) = &caller.capabilities {
            let ok = caps.allows(&chan, verb);
            steps.push(format!("caps    {:<5} the caller's capabilities {caps}", if ok { "allow" } else { "deny" }));
            if allowed && !ok {
                allowed = false;
                decided_by = format!("the caller's capabilities ({caps})");
                decided_id = DECIDED_BY_TOKEN.to_string();
                grant = None;
            }
        }
        if caller.boards.is_some() {
            let board = &self.address().board;
            let ok = caller.may_use_board(board);
            let only = caller.boards_text();
            steps.push(format!("board   {:<5} the caller's token is for the boards {only}", if ok { "allow" } else { "deny" }));
            if allowed && !ok {
                allowed = false;
                decided_by = format!("the caller's token, which is for the boards {only} only");
                decided_id = DECIDED_BY_TOKEN.to_string();
                grant = None;
            }
        }
        Explanation { allowed, decided_by, steps, decided_id, grant }
    }

    /// Check `verb` on `channel` (None: the board as a whole) for `caller`, with the grants as `rd` reads them.
    pub(crate) fn check(&self, rd: &mut dyn Rd, caller: &Caller, channel: Option<&str>, verb: Verb) -> Result<()> {
        let grants = self.grants(rd)?;
        self.check_with(&grants, caller, channel, verb)
    }

    pub(crate) fn check_with(&self, grants: &BoardGrants, caller: &Caller, channel: Option<&str>, verb: Verb) -> Result<()> {
        check_profile(caller)?;
        let ex = self.explain_with(grants, caller, channel, verb);
        if ex.allowed {
            return Ok(());
        }
        let on = channel.unwrap_or("the board");
        Err(BoardError::new(Code::Forbidden, Some(verb.as_str()), format!("{} may not {verb} on {on}: denied by {}", caller.actor(), ex.decided_by)).with(|d| {
            d.verb = Some(verb.as_str().to_string());
            d.channel = channel.map(str::to_string);
            d.decided_by = Some(ex.decided_by.clone());
            d.decided_by_id = Some(ex.decided_id.clone());
        }))
    }

    /// Whether `subject` may do `verb` on `channel` (None: the board as a whole), and what decided (`ExplainGrant`).
    /// Needs `read` on the board as a whole, not on the channel: a caller may ask why it is refused there.
    pub fn explain_grant(&self, caller: &Caller, subject: &Caller, channel: Option<&str>, verb: Verb) -> Result<Explanation> {
        if let Some(c) = channel {
            channel::parse(c)?;
        }
        let (ex, _) = self.snapshot(|rd| {
            let grants = self.grants(rd)?;
            self.check_with(&grants, caller, None, Verb::Read)?;
            Ok(self.explain_with(&grants, subject, channel, verb))
        })?;
        self.inner.count_read();
        Ok(ex)
    }

    /// The board's grants, the implicit one included (`ListGrants`; needs `manage` on the board).
    pub fn list_grants(&self, caller: &Caller) -> Result<(Vec<GrantEntry>, Header)> {
        let (out, snap) = self.snapshot(|rd| {
            self.check(rd, caller, None, Verb::Manage)?;
            let stored = self.stored_grants(rd)?;
            let mut out = vec![];
            if !stored.iter().any(|g| g.subject == Subject::Everyone && g.pattern == Pattern::Any) {
                out.push(GrantEntry { grant: Grant::new(Subject::Everyone, Pattern::Any, self.implicit_grant), implicit: true });
            }
            out.extend(stored.into_iter().map(|grant| GrantEntry { grant, implicit: false }));
            Ok(out)
        })
        .map_err(|e| self.fail(e))?;
        self.inner.count_read();
        Ok((out, Header { revision: snap.head, cursor: self.cursor_of(&snap), replayed: false }))
    }

    /// Set a grant, replacing the one of the same subject and pattern (`PutGrant`; needs `manage` on the board).
    pub fn put_grant(&self, caller: &Caller, grant: Grant, idempotency_key: Option<&str>) -> Result<(Grant, Header)> {
        check_pattern(&grant.pattern)?;
        let idem = idempotency_key.map(|k| Idem { key: k.to_string(), digest: crate::store::digest("put_grant", &grant) });
        self.write(caller, idem, |ctx| {
            self.check(ctx, caller, None, Verb::Manage)?;
            let mut stored = self.stored_grants(ctx)?;
            if stored.contains(&grant) {
                return Ok(Outcome::Unchanged(grant));
            }
            match stored.iter_mut().find(|g| g.subject == grant.subject && g.pattern == grant.pattern) {
                Some(g) => g.verbs = grant.verbs,
                None => stored.push(grant.clone()),
            }
            self.save_grants(ctx, &stored, &grant, false)?;
            Ok(Outcome::Changed(grant))
        })
    }

    /// Replace the stored grant whose id is `id` ([`grant_id`]) by `grant` in one write (`PutGrant` with an id; needs
    /// `manage`), also when the subject or pattern changes: the old one is removed and the new one set, or neither.
    /// A grant of the new subject and pattern that was there already is replaced too. `not-found` reason `grant` if
    /// no stored grant has the id. Appends `grant.changed` for the removed grant (when it is another subject or
    /// pattern) and for the one set.
    pub fn replace_grant(&self, caller: &Caller, id: &str, grant: Grant, idempotency_key: Option<&str>) -> Result<(Grant, Header)> {
        check_pattern(&grant.pattern)?;
        let idem = idempotency_key.map(|k| Idem { key: k.to_string(), digest: crate::store::digest("replace_grant", &(id, &grant)) });
        self.write(caller, idem, |ctx| {
            self.check(ctx, caller, None, Verb::Manage)?;
            let mut stored = self.stored_grants(ctx)?;
            let i = stored
                .iter()
                .position(|g| grant_id(g) == id)
                .ok_or_else(|| BoardError::not_found("grant", format!("no grant {id}: ListGrants for their ids")))?;
            if stored[i] == grant {
                return Ok(Outcome::Unchanged(grant));
            }
            let same_key = stored[i].subject == grant.subject && stored[i].pattern == grant.pattern;
            let old = stored.remove(i);
            match stored.iter_mut().find(|g| g.subject == grant.subject && g.pattern == grant.pattern) {
                Some(g) => g.verbs = grant.verbs,
                None => stored.push(grant.clone()),
            }
            if !same_key {
                self.save_grants(ctx, &stored, &old, true)?;
            }
            self.save_grants(ctx, &stored, &grant, false)?;
            Ok(Outcome::Changed(grant))
        })
    }

    /// Remove the grant of a subject and pattern (`DeleteGrant`; needs `manage`). `not-found` reason `grant` if none.
    pub fn delete_grant(&self, caller: &Caller, subject: &Subject, pattern: &Pattern) -> Result<(Grant, Header)> {
        self.write(caller, None, |ctx| {
            self.check(ctx, caller, None, Verb::Manage)?;
            let mut stored = self.stored_grants(ctx)?;
            let i = stored
                .iter()
                .position(|g| g.subject == *subject && g.pattern == *pattern)
                .ok_or_else(|| BoardError::not_found("grant", format!("no grant to {subject} on {pattern}")))?;
            let removed = stored.remove(i);
            self.save_grants(ctx, &stored, &removed, true)?;
            Ok(Outcome::Changed(removed))
        })
    }

    fn save_grants(&self, ctx: &mut Ctx, stored: &[Grant], changed: &Grant, removed: bool) -> Result<()> {
        let key = self.key(&[]);
        ctx.put(GRANTS, &key, &stored.to_vec())?;
        ctx.emit(
            crate::events::types::GRANT_CHANGED,
            Some(&format!("grant/{}/{}", changed.subject, changed.pattern)),
            None,
            None,
            None,
            serde_json::json!({ "grant": changed, "removed": removed }),
        )?;
        Ok(())
    }
}

/// A caller's profile name follows the rule of §2.1 (a channel segment of at most 64 bytes), so that it can stand in
/// a direct channel's name; `invalid` reason `options` otherwise.
pub(crate) fn check_profile(caller: &Caller) -> Result<()> {
    match &caller.profile {
        Some(p) => crate::board::check_name("profile", p.as_str()),
        None => Ok(()),
    }
}

/// A grant's pattern names a board channel path or a prefix of one, whether or not the channel exists yet; never a
/// direct channel, which its members' membership alone decides (§9.3).
fn check_pattern(p: &Pattern) -> Result<()> {
    let c = match p {
        Pattern::Any => return Ok(()),
        Pattern::Subtree(c) | Pattern::Exact(c) => c.as_str().trim_end_matches('/'),
    };
    if c == channel::DIRECT || c.starts_with("direct/") {
        return Err(BoardError::field(format!("grant pattern {p}: direct channels are their members' only; no grant applies to them (spec/board.md §9.3)")));
    }
    channel::parse(c)?;
    Ok(())
}
