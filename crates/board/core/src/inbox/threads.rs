//! Read state and following per thread (§7.4): a forward-only read cursor per actor and thread, `MarkRead`, the
//! threads an actor follows (from its first item in them, from the first item addressed to it, or `Follow`), and the
//! unread counts that `Threads`, `Inbox` and the digest read.

use super::*;
use crate::items::first_at_or_after;
use crate::store::{SeqEntry, ThreadRec, TSEQ};

/// Why an actor follows a thread (§7.4).
pub mod follow_reasons {
    /// It wrote the root or a reply.
    pub const AUTHOR: &str = "author";
    /// An item of the thread was addressed to it.
    pub const ADDRESSED: &str = "addressed";
    /// It called `Follow`.
    pub const FOLLOW: &str = "follow";
}

/// The most followed threads `Inbox` lists (§7.4).
pub const MAX_FOLLOWING_LISTED: usize = 100;

/// An actor's read cursor in a thread, as (revision, stream seq) like the channels' ([`InboxRec`]).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ThreadReadRec {
    pub channel: String,
    pub at: (u64, u64),
}

/// Whether an actor follows a thread; `following` false is an `Unfollow` the automatic following respects.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct FollowRec {
    pub channel: String,
    pub following: bool,
    /// [`follow_reasons`] when following.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub at: i64,
}

/// The answer of `MarkRead` (§7.4).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ThreadRead {
    /// The thread (its root's id).
    pub thread: String,
    pub channel: String,
    /// The caller's read cursor in the thread after the call.
    pub cursor: Cursor,
    /// The thread's items after the caller's read position (the later of this cursor and the channel's) that it
    /// did not write.
    pub unread: u64,
}

/// The answer of `Follow` and `Unfollow` (§7.4).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Following {
    /// The thread (its root's id).
    pub thread: String,
    pub channel: String,
    pub following: bool,
    /// [`follow_reasons`], when following.
    pub reason: Option<String>,
}

impl Board {
    /// The thread an id names (a root, or any item of it: its thread), and its channel, checked for `read`.
    fn thread_named(&self, rd: &mut dyn Rd, caller: &Caller, id: &str) -> Result<(String, String, ThreadRec)> {
        let id = &self.resolve_id(rd, caller, id)?;
        let s = self.load(rd, id).map_err(|e| if e.code == Code::NotFound { BoardError::not_found("thread", format!("no thread {id:?} on this board")) } else { e })?;
        let (thread, channel) = (s.item.thread.clone(), s.item.channel.clone());
        self.check(rd, caller, Some(&channel), Verb::Read)?;
        let t = self.thread_rec(rd, &channel, &thread)?;
        Ok((thread, channel, t))
    }

    pub(crate) fn thread_read_rec(&self, rd: &mut dyn Rd, me: &Actor, thread: &str) -> Result<Option<ThreadReadRec>> {
        get_json(rd, TREAD, &self.key(&[&actor_key(me), thread]))
    }

    pub(crate) fn follow_rec(&self, rd: &mut dyn Rd, me: &Actor, thread: &str) -> Result<Option<FollowRec>> {
        get_json(rd, FOLLOW, &self.key(&[&actor_key(me), thread]))
    }

    /// Whether `me` follows the thread.
    pub(crate) fn follows(&self, rd: &mut dyn Rd, me: &Actor, thread: &str) -> Result<bool> {
        Ok(self.follow_rec(rd, me, thread)?.is_some_and(|f| f.following))
    }

    /// The stream seq from which a thread's items are unread to `me`: the later of its channel's read cursor and its
    /// own.
    pub(crate) fn thread_unread_from(&self, rd: &mut dyn Rd, rec: &InboxRec, me: &Actor, channel: &str, thread: &str) -> Result<u64> {
        let own = self.thread_read_rec(rd, me, thread)?.map(|r| r.at.1).unwrap_or(0);
        Ok(rec.unread_from(channel).max(own))
    }

    /// The thread's items after `me`'s read position that `me` did not write (§7.4).
    pub(crate) fn thread_unread(&self, rd: &mut dyn Rd, rec: &InboxRec, me: &Actor, channel: &str, thread: &str, t: &ThreadRec) -> Result<u64> {
        let from = self.thread_unread_from(rd, rec, me, channel, thread)?;
        if t.last_eseq < from {
            return Ok(0);
        }
        let first = first_at_or_after(rd, TSEQ, &|n| self.tseq_key(thread, n), 0, t.replies, from)?;
        let mine = actor_key(me);
        let prefix = self.prefix(&[thread]);
        let mut after = (first > 0).then(|| self.tseq_key(thread, first - 1));
        let mut unread = 0;
        loop {
            let page = rd.scan_raw(TSEQ, &prefix, after.as_deref(), 500)?;
            let n = page.len();
            for (k, v) in page {
                let e: SeqEntry = crate::store::decode(TSEQ, &v)?;
                let author = match e.author {
                    Some(a) => a,
                    None => actor_key(&self.load(rd, &e.id)?.item.author),
                };
                if author != mine {
                    unread += 1;
                }
                after = Some(k);
            }
            if n < 500 {
                return Ok(unread);
            }
        }
    }

    /// The thread's info for `me`: root, replies, last item, unread and following, and the parts' fields.
    pub(crate) fn thread_info(&self, rd: &mut dyn Rd, rec: &InboxRec, me: &Actor, channel: &str, t: &ThreadRec) -> Result<(ThreadInfo, crate::store::StoredItem)> {
        let root = self.load(rd, &t.root)?;
        let last = if t.last == t.root { root.clone() } else { self.load(rd, &t.last)? };
        let unread = self.thread_unread(rd, rec, me, channel, &t.root, t)?;
        let following = self.follows(rd, me, &t.root)?;
        let mut info = ThreadInfo { task_state: None, root: root.item, replies: t.replies, last: last.item.clone(), unread, following }; // part-slot
        for p in crate::part::all() {
            p.thread_info(&mut info);
        }
        Ok((info, last))
    }

    /// The followed threads with unread items in the channels the caller may read, newest activity first, at most
    /// [`MAX_FOLLOWING_LISTED`] (`Inbox`'s `following`, §7.4).
    pub(crate) fn following_unread(&self, rd: &mut dyn Rd, can_read: &dyn Fn(&str) -> bool, rec: &InboxRec, me: &Actor) -> Result<Vec<ThreadInfo>> {
        let prefix = self.prefix(&[&actor_key(me)]);
        let mut found: Vec<(u64, ThreadInfo)> = vec![];
        for (k, f) in scan_json::<FollowRec>(rd, FOLLOW, &prefix)? {
            if !f.following || !can_read(&f.channel) {
                continue;
            }
            let thread = &k[prefix.len()..];
            let Some(t) = get_json::<ThreadRec>(rd, crate::store::THREAD, &self.key(&[&f.channel, thread]))? else { continue };
            if self.thread_unread(rd, rec, me, &f.channel, thread, &t)? == 0 {
                continue;
            }
            let (info, _) = self.thread_info(rd, rec, me, &f.channel, &t)?;
            found.push((t.last_eseq, info));
        }
        found.sort_by_key(|(e, _)| std::cmp::Reverse(*e));
        Ok(found.into_iter().take(MAX_FOLLOWING_LISTED).map(|(_, i)| i).collect())
    }

    /// The actor's read cursors per thread (stream seq) and the threads it follows, for its digest.
    pub(crate) fn thread_states(&self, rd: &mut dyn Rd, me: &Actor) -> Result<(BTreeMap<String, u64>, std::collections::BTreeSet<String>)> {
        let prefix = self.prefix(&[&actor_key(me)]);
        let read = scan_json::<ThreadReadRec>(rd, TREAD, &prefix)?.into_iter().map(|(k, r)| (k[prefix.len()..].to_string(), r.at.1)).collect();
        let follows = scan_json::<FollowRec>(rd, FOLLOW, &prefix)?.into_iter().filter(|(_, f)| f.following).map(|(k, _)| k[prefix.len()..].to_string()).collect();
        Ok((read, follows))
    }

    /// Move the caller's read cursor in a thread forward (§7.4, `MarkRead`) to a cursor or an item id (None: the
    /// thread's last item), and clear its mentions in the thread before it. Never back; a call that moves nothing
    /// takes no revision. Appends no event.
    pub fn mark_read(&self, caller: &Caller, thread: &str, cursor: Option<&str>) -> Result<(ThreadRead, Header)> {
        let me = caller.actor();
        let ak = actor_key(&me);
        self.write(caller, None, |ctx| {
            let (thread, channel, t) = self.thread_named(ctx, caller, thread)?;
            let cur = match cursor {
                Some(s) => self.resolve_cursor(ctx, s)?,
                None => self.load(ctx, &t.last)?.cursor(self.inner.tag),
            };
            let key = self.key(&[&ak, &thread]);
            let old = get_json::<ThreadReadRec>(ctx, TREAD, &key)?;
            let moved = old.as_ref().is_none_or(|o| cur.seq > o.at.1);
            let at = if moved { (cur.revision, cur.seq) } else { old.as_ref().expect("not moved: there is one").at };
            if moved {
                ctx.put(TREAD, &key, &ThreadReadRec { channel: channel.clone(), at })?;
                for (k, id) in scan_json::<String>(ctx, MENTION, &self.prefix(&[&ak, &channel]))? {
                    let seq = k.rsplit('|').next().and_then(|s| s.parse::<u64>().ok()).unwrap_or(u64::MAX);
                    if seq < at.1 && self.load(ctx, &id).is_ok_and(|s| s.item.thread == thread) {
                        ctx.delete(MENTION, &k)?;
                    }
                }
            }
            let rec = self.inbox_rec(ctx, &me)?;
            let unread = self.thread_unread(ctx, &rec, &me, &channel, &thread, &t)?;
            let answer = ThreadRead { thread, channel, cursor: Cursor::new(self.inner.tag, at.0, at.1), unread };
            Ok(if moved { Outcome::Changed(answer) } else { Outcome::Unchanged(answer) })
        })
    }

    /// Follow a thread (§7.4, `Follow`): its items go into the caller's digest's `following` section and its unread
    /// count into `Inbox`. Following again changes nothing.
    pub fn follow(&self, caller: &Caller, thread: &str) -> Result<(Following, Header)> {
        self.set_following(caller, thread, true)
    }

    /// Stop following a thread (§7.4, `Unfollow`), and stay out of it, whatever the caller writes or is addressed in
    /// it, until it calls [`Board::follow`].
    pub fn unfollow(&self, caller: &Caller, thread: &str) -> Result<(Following, Header)> {
        self.set_following(caller, thread, false)
    }

    fn set_following(&self, caller: &Caller, thread: &str, on: bool) -> Result<(Following, Header)> {
        let me = caller.actor();
        self.write(caller, None, |ctx| {
            let (thread, channel, _) = self.thread_named(ctx, caller, thread)?;
            let key = self.key(&[&actor_key(&me), &thread]);
            if let Some(f) = get_json::<FollowRec>(ctx, FOLLOW, &key)? {
                if f.following == on {
                    return Ok(Outcome::Unchanged(Following { thread, channel, following: on, reason: f.reason }));
                }
            }
            let reason = on.then(|| follow_reasons::FOLLOW.to_string());
            ctx.put(FOLLOW, &key, &FollowRec { channel: channel.clone(), following: on, reason: reason.clone(), at: ctx.now_ms() })?;
            Ok(Outcome::Changed(Following { thread, channel, following: on, reason }))
        })
    }
}

/// In a post's transaction: its author follows the thread, and so does every actor it is addressed to, unless they
/// follow it already or unfollowed it (§7.4). The board's own items follow nothing.
pub(crate) fn item_posted(ctx: &mut Ctx, item: &Item) -> Result<()> {
    let board_actor = super::board_actor();
    let mut who: Vec<(&Actor, &str)> = vec![];
    if item.author != board_actor {
        who.push((&item.author, follow_reasons::AUTHOR));
    }
    for a in &item.to {
        if *a != board_actor && who.iter().all(|(w, _)| *w != a) {
            who.push((a, follow_reasons::ADDRESSED));
        }
    }
    for (a, reason) in who {
        let key = ctx.board.key(&[&actor_key(a), &item.thread]);
        if get_json::<FollowRec>(ctx, FOLLOW, &key)?.is_none() {
            ctx.put(FOLLOW, &key, &FollowRec { channel: item.channel.clone(), following: true, reason: Some(reason.to_string()), at: ctx.now_ms() })?;
        }
    }
    Ok(())
}
