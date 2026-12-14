//! The calls of part `inbox` (spec/board.md §7: inboxes, wakes, digests, read state and following per thread, presence), over mascc-board's inbox.

use crate::convert as cv;
use mascc_board::{Board, BoardError, Caller, Result};
use mascc_proto::board::v1 as pb;

/// The part's name in `Open`'s `parts` (§1.3).
pub const PART: &str = "inbox";
/// Whether every call of the part is wired to the library.
pub const BUILT: bool = true;

pub fn inbox(b: &Board, c: &Caller, r: pb::InboxRequest) -> Result<pb::InboxResponse> {
    let req = mascc_board::InboxRequest { budget_bytes: r.budget_bytes.filter(|n| *n > 0).map(|n| n as usize), due_only: r.due_only.unwrap_or(true) };
    let i = b.inbox(c, &req)?;
    Ok(pb::InboxResponse {
        header: cv::header(&i.header),
        wakes: i.wakes.iter().map(cv::wake).collect(),
        digest: Some(cv::digest(&i.digest)),
        read_cursors: i.read_cursors.iter().map(|r| pb::ReadCursor { channel: r.channel.clone(), cursor: r.cursor.to_string() }).collect(),
        mentions: i.mentions as i64,
        following: i.following.iter().map(cv::thread).collect(),
    })
}

pub fn mark_read(b: &Board, c: &Caller, r: pb::MarkReadRequest) -> Result<pb::MarkReadResponse> {
    let (t, h) = b.mark_read(c, &r.thread, r.cursor.as_deref().filter(|s| !s.is_empty()))?;
    Ok(pb::MarkReadResponse { header: cv::header(&h), thread: t.thread, channel: t.channel, cursor: t.cursor.to_string(), unread: t.unread as i64 })
}

pub fn follow(b: &Board, c: &Caller, r: pb::FollowRequest) -> Result<pb::FollowResponse> {
    let (f, h) = b.follow(c, &r.thread)?;
    Ok(pb::FollowResponse { header: cv::header(&h), thread: f.thread, channel: f.channel, following: f.following, reason: f.reason.unwrap_or_default() })
}

pub fn unfollow(b: &Board, c: &Caller, r: pb::UnfollowRequest) -> Result<pb::UnfollowResponse> {
    let (f, h) = b.unfollow(c, &r.thread)?;
    Ok(pb::UnfollowResponse { header: cv::header(&h), thread: f.thread, channel: f.channel, following: f.following })
}

pub fn ack_inbox(b: &Board, c: &Caller, r: pb::AckInboxRequest) -> Result<pb::AckInboxResponse> {
    let ack = mascc_board::InboxAck { wakes: r.wakes, read_cursors: r.read_cursors.into_iter().map(|rc| (rc.channel, rc.cursor)).collect(), read_all_to: r.read_all_to };
    let (a, h) = b.ack_inbox(c, &ack)?;
    Ok(pb::AckInboxResponse { header: cv::header(&h), read_cursors: a.read_cursors.iter().map(|r| pb::ReadCursor { channel: r.channel.clone(), cursor: r.cursor.to_string() }).collect() })
}

pub fn set_presence(b: &Board, c: &Caller, r: pb::SetPresenceRequest) -> Result<pb::SetPresenceResponse> {
    let p = match pb::Presence::try_from(r.presence) {
        Ok(pb::Presence::Active) => mascc_board::Presence::Active,
        Ok(pb::Presence::Idle) => mascc_board::Presence::Idle,
        Ok(pb::Presence::Gone) => mascc_board::Presence::Gone,
        _ => return Err(BoardError::field("presence: active, idle or gone")),
    };
    let (_, h) = b.set_presence(c, p, r.session.as_deref())?;
    Ok(pb::SetPresenceResponse { header: cv::header(&h) })
}
