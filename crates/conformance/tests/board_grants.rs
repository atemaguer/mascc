//! The board: grants, private channels and `ExplainGrant` (spec/board.md §9.3, §2.8, §3.4). Every test skips while
//! `mascc board serve` is not built, or has no `grants` part (src/board.rs).
//!
//! Locally there is one principal, the OS user (§9.2); its agents are profiles. A profile's own grants narrow the
//! principal's (§9.3), so the tests give the principal every verb on `*` and narrow its profiles.

use mascc_conformance::board::*;
use mascc_conformance::board_or_skip;

const ALL: &[&str] = &["read", "post", "label", "claim", "assign", "sync", "manage"];

fn grant(principal: &str, profile: &str, pattern: &str, verbs: &[&str]) -> pb::Grant {
    pb::Grant {
        principal: principal.into(),
        profile: profile.into(),
        pattern: pattern.into(),
        verbs: verbs.iter().map(|v| v.to_string()).collect(),
        ..Default::default()
    }
}

/// The person keeps every verb on `*` (and so `manage`), before any narrowing.
fn keep_all(me: &Board) -> pb::Grant {
    me.put_grant(grant(&me.actor().principal, "", "*", ALL)).expect("PutGrant")
}

fn read_channel(b: &Board, channel: &str) -> Result<pb::ReadResponse, Fail> {
    b.read(pb::ReadRequest { scope: Some(pb::read_request::Scope::Channel(channel.into())), ..Default::default() })
}

/// board.md §2.8, §9.3: with no grant set every call is allowed, and `ExplainGrant` says `default` (the local
/// board's implicit grant on `*`) decided.
#[test]
fn with_no_grant_the_default_allows_everything() {
    let b = board_or_skip!("core", "grants");
    let me = b.person();
    let p = me.actor().principal;
    let list = me.ok("ListGrants", |mut c| async move { c.list_grants(pb::ListGrantsRequest::default()).await });
    assert!(list.grants.is_empty());
    for verb in ALL {
        let e = me.explain(&p, Some("fx"), "dev/anything", verb);
        assert!(e.allowed, "{verb}: {e:?}");
        assert_eq!(e.decided_by, "default");
        assert!(e.grant.is_none());
    }
}

/// board.md §9.3: of the grants whose pattern matches a channel, the most specific decides alone: an exact channel,
/// else the longest prefix, else `*`; a refused call fails `forbidden` naming the verb, the channel and what decided.
#[test]
fn the_most_specific_grant_decides_alone() {
    let b = board_or_skip!("core", "grants");
    let me = b.person();
    let p = me.actor().principal;
    keep_all(&me);
    let star = me.put_grant(grant(&p, "fx", "*", &["read", "post"])).expect("grant");
    let dev = me.put_grant(grant(&p, "fx", "dev/", &["read"])).expect("grant");
    let deep = me.put_grant(grant(&p, "fx", "dev/open/", &["read", "post"])).expect("grant");
    let exact = me.put_grant(grant(&p, "fx", "dev/open/locked", &["read"])).expect("grant");
    let fx = b.agent("fx");
    let cases = [
        ("ops", true, &star),
        ("dev/x", false, &dev),
        ("dev/open/x", true, &deep),
        ("dev/open/x/y", true, &deep),
        ("dev/open/locked", false, &exact),
        ("dev", true, &star),
    ];
    for (channel, allowed, by) in cases {
        let e = me.explain(&p, Some("fx"), channel, "post");
        assert_eq!((e.allowed, e.decided_by.as_str()), (allowed, by.id.as_str()), "{channel}: {e:?}");
        let r = fx.post(channel, note("x"));
        if allowed {
            assert!(r.is_ok(), "{channel}: {r:?}");
        } else {
            let f = assert_fails(r, "forbidden", "");
            assert_eq!(f.error.verb.as_deref(), Some("post"), "{f:?}");
            assert_eq!(f.error.channel.as_deref(), Some(channel));
            assert_eq!(f.error.decided_by.as_deref(), Some(by.id.as_str()));
        }
    }
}

/// board.md §9.3, §8.5: a private channel is grants on that channel alone: a non-member without `read`, its members
/// with it. A non-member cannot read it by any path: `Read`, `Threads`, `Wait` on it exactly fail `forbidden`;
/// `Events` and `Wait` without a channel filter, or with a prefix that covers it, never carry its items and never fail
/// for them.
#[test]
fn a_private_channel_does_not_leak() {
    let b = board_or_skip!("core", "grants");
    let me = b.person();
    let p = me.actor().principal;
    keep_all(&me);
    for prof in ["fx", "gx"] {
        me.put_grant(grant(&p, prof, "*", &["read", "post", "label", "claim"])).expect("grant");
    }
    me.put_grant(grant(&p, "fx", "team/secret", &["post"])).expect("fx: no read on team/secret");
    me.put_grant(grant(&p, "gx", "team/secret", &["read", "post"])).expect("gx: a member");
    let (fx, gx) = (b.agent("fx"), b.agent("gx"));
    let start = fx.now().cursor;
    let mut stream = fx.events(pb::EventsRequest::default()).expect("an unfiltered stream is never refused (§8.5)");
    let hidden = gx.say("team/secret", "the plan");
    gx.answer(&hidden.id, "more of the plan");
    let open = gx.say("team/public", "hello");
    assert!(read_channel(&gx, "team/secret").is_ok(), "a member reads it");
    let f = assert_fails(read_channel(&fx, "team/secret"), "forbidden", "");
    assert_eq!(f.error.verb.as_deref(), Some("read"));
    assert_fails(fx.read(pb::ReadRequest { scope: Some(pb::read_request::Scope::Thread(hidden.id.clone())), ..Default::default() }), "forbidden", "");
    let req = pb::ThreadsRequest { channel: "team/secret".into(), ..Default::default() };
    assert_fails(fx.call(|mut c| async move { c.threads(req).await }), "forbidden", "");
    let wait = |channels: &[&str]| {
        fx.wait(pb::WaitRequest {
            cursor: Some(start.clone()),
            filter: Some(pb::EventFilter { channels: channels.iter().map(|c| c.to_string()).collect(), ..Default::default() }),
            timeout_ms: Some(10),
            limit: Some(1000),
        })
    };
    assert_fails(wait(&["team/secret"]), "forbidden", "");
    let exact = pb::EventsRequest { filter: Some(pb::EventFilter { channels: vec!["team/secret".into()], ..Default::default() }), ..Default::default() };
    assert_eq!(fx.events(exact).map(drop).expect_err("Events on the channel exactly").code(), "forbidden");
    // Unfiltered, and with a prefix that covers it: the public post arrives, nothing of the secret channel does.
    for channels in [&[][..], &["team/"]] {
        let w = wait(channels).unwrap_or_else(|f| panic!("Wait {channels:?} omits what the caller may not read, never refuses (§8.5): {f:?}"));
        assert!(w.events.iter().all(|e| e.channel.as_deref() != Some("team/secret")), "{channels:?}: {:?}", types_of(&w.events));
        assert!(w.events.iter().any(|e| e.subject == open.id), "{channels:?}: {:?}", types_of(&w.events));
    }
    let got = stream_events(&stream.until(std::time::Duration::from_secs(2), |_| false));
    assert!(got.iter().all(|e| e.channel.as_deref() != Some("team/secret")), "the stream never carries the secret channel: {:?}", types_of(&got));
    assert!(got.iter().any(|e| e.subject == open.id), "it carries the public post: {:?}", types_of(&got));
    let chans = fx.ok("Channels", |mut c| async move { c.channels(pb::ChannelsRequest::default()).await }).channels;
    assert!(chans.iter().all(|c| c.name != "team/secret"), "Channels leaves out what the caller may not read (§9.3): {chans:?}");
    let e = me.explain(&p, Some("fx"), "team/secret", "read");
    assert!(!e.allowed);
    assert_eq!(e.grant.as_ref().map(|g| g.pattern.as_str()), Some("team/secret"));
}

/// board.md §9.3: a profile's own grants narrow its principal's; a profile that has grants, none of which matches a
/// channel, has no verb there; a profile with no grants is not narrowed.
#[test]
fn a_profile_with_grants_has_only_those() {
    let b = board_or_skip!("core", "grants");
    let me = b.person();
    let p = me.actor().principal;
    keep_all(&me);
    me.put_grant(grant(&p, "fx", "dev/", &["read", "post"])).expect("fx: dev/ only");
    let (fx, gx) = (b.agent("fx"), b.agent("gx"));
    assert!(fx.post("dev/x", note("in dev/")).is_ok());
    let f = assert_fails(fx.post("ops", note("outside dev/")), "forbidden", "");
    assert_eq!(f.error.verb.as_deref(), Some("post"));
    assert!(!me.explain(&p, Some("fx"), "ops", "read").allowed, "no grant of fx matches ops: no verb there");
    assert!(gx.post("ops", note("gx has no grants of its own")).is_ok(), "not narrowed");
    assert!(me.explain(&p, Some("gx"), "ops", "manage").allowed);
}

/// board.md §9.3: calls on the board as a whole are decided by the grants on `*` alone: `manage` on a channel does
/// not allow `RegisterSchema` or the grant calls.
#[test]
fn board_wide_calls_are_decided_on_star() {
    let b = board_or_skip!("core", "grants");
    let me = b.person();
    let p = me.actor().principal;
    keep_all(&me);
    me.put_grant(grant(&p, "fx", "*", &["read", "post"])).expect("grant");
    me.put_grant(grant(&p, "fx", "dev", ALL)).expect("grant: everything on dev");
    let fx = b.agent("fx");
    let f = assert_fails(fx.register_schema("x.s", 1, serde_json::json!({"type": "object"})), "forbidden", "");
    assert_eq!(f.error.verb.as_deref(), Some("manage"));
    assert_fails(fx.put_grant(grant(&p, "fx", "ops", ALL)), "forbidden", "");
    assert!(fx.ok("ListSchemas", |mut c| async move { c.list_schemas(pb::ListSchemasRequest::default()).await }).schemas.is_empty(), "`read` on `*`");
}

/// board.md §3.4, §9.3: only an item's author, or an actor with `manage`, edits or deletes it.
#[test]
fn edit_and_delete_need_the_author_or_manage() {
    let b = board_or_skip!("core", "grants");
    let me = b.person();
    let p = me.actor().principal;
    keep_all(&me);
    me.put_grant(grant(&p, "fx", "*", &["read", "post"])).expect("grant");
    let fx = b.agent("fx");
    let mine = me.say("dev", "the person's");
    let theirs = fx.say("dev", "fx's");
    let edit = |b: &Board, id: &str| b.edit(pb::EditRequest { item: id.into(), text: Some("changed".into()), ..Default::default() });
    assert_fails(edit(&fx, &mine.id), "forbidden", "");
    assert_fails(fx.delete(&mine.id, None), "forbidden", "");
    assert!(edit(&fx, &theirs.id).is_ok(), "its own item");
    assert!(edit(&me, &theirs.id).is_ok(), "`manage` edits any item");
    assert!(me.delete(&theirs.id, None).is_ok());
}

/// board.md §9.3: each call needs its verb: `label` for Label, `manage` for schemas and grants, `claim` for claims;
/// a refused call writes nothing.
#[test]
fn each_call_needs_its_verb() {
    let b = board_or_skip!("core", "grants", "tasks");
    let me = b.person();
    let p = me.actor().principal;
    keep_all(&me);
    me.put_grant(grant(&p, "fx", "*", &["read", "post"])).expect("grant");
    let fx = b.agent("fx");
    let it = fx.say("dev", "x");
    let t = me.new_task("dev", "t", &[]);
    let before = me.now();
    let verb = |r: Result<(), Fail>, v: &str| {
        let f = assert_fails(r, "forbidden", "");
        assert_eq!(f.error.verb.as_deref(), Some(v), "{f:?}");
    };
    verb(fx.label(pb::LabelRequest { item: it.id.clone(), set: [("a".to_string(), "1".to_string())].into(), ..Default::default() }).map(drop), "label");
    verb(fx.register_schema("x.s", 1, serde_json::json!({"type": "object"})).map(drop), "manage");
    verb(fx.put_grant(grant(&p, "fx", "*", ALL)).map(drop), "manage");
    verb(fx.claim(&t.id, None).map(drop), "claim");
    verb(fx.cancel(&t.id).map(drop), "assign");
    assert!(me.events_after(&before.cursor).is_empty(), "refused calls write nothing");
    assert!(fx.ready_tasks("dev").is_empty(), "ReadyTasks lists only the tasks the caller may claim (§5.4)");
    me.put_grant(grant(&p, "fx", "dev", &["read"])).expect("grant: dev read-only for fx");
    verb(fx.post("dev", note("y")).map(drop), "post");
    assert!(fx.post("ops", note("y")).is_ok(), "`*` still decides elsewhere");
}

/// board.md §9.3, §8.2: grants are listed, replaced by id, deleted (`not-found` for an unknown one), each change a
/// `grant.changed`; the implicit default stays while other grants exist, and decides again once the principal's own
/// grant on `*` is deleted.
#[test]
fn grants_are_managed_and_the_default_returns() {
    let b = board_or_skip!("core", "grants");
    let me = b.person();
    let p = me.actor().principal;
    let cursor = me.now().cursor;
    let all = keep_all(&me);
    let g = me.put_grant(grant(&p, "fx", "dev/", &["read"])).expect("grant");
    let replaced = me.put_grant(pb::Grant { id: g.id.clone(), ..grant(&p, "fx", "dev/", &["read", "post"]) }).expect("replace");
    assert_eq!(replaced.id, g.id);
    assert_eq!(replaced.verbs, vec!["read".to_string(), "post".to_string()]);
    let req = pb::ListGrantsRequest { principal: Some(p.clone()) };
    let list = me.ok("ListGrants", |mut c| async move { c.list_grants(req).await }).grants;
    assert_eq!(list.len(), 2, "{list:?}");
    let delete = |id: &str| {
        let req = pb::DeleteGrantRequest { grant: id.into() };
        me.call(|mut c| async move { c.delete_grant(req).await })
    };
    delete(&g.id).expect("delete");
    assert_fails(delete(&g.id), "not-found", "grant");
    let e = me.explain(&p, Some("fx"), "dev/x", "manage");
    assert_eq!((e.allowed, e.decided_by.as_str()), (true, all.id.as_str()), "the principal's grant on `*` took the default's place: {e:?}");
    delete(&all.id).expect("delete the last");
    let e = me.explain(&p, Some("fx"), "dev/x", "manage");
    assert!(e.allowed && e.decided_by == "default", "{e:?}");
    let changes = me.events_after(&cursor).into_iter().filter(|e| e.r#type == ev::GRANT_CHANGED).count();
    assert_eq!(changes, 5, "two puts, a replace, two deletes");
}

/// board.md §9.3: a pattern is a channel, a prefix ending in `/`, or `*`; anything else and unknown verbs are
/// refused, and so is a pattern under `direct/` (direct channels are their members' only), with reason `field`.
#[test]
fn grant_patterns_and_verbs_are_checked() {
    let b = board_or_skip!("core", "grants");
    let me = b.person();
    let p = me.actor().principal;
    for (pattern, verbs) in [("dev*", &["read"][..]), ("Dev", &["read"]), ("dev", &["fly"]), ("", &["read"])] {
        assert_fails(me.put_grant(grant(&p, "", pattern, verbs)), "invalid", "");
    }
    for pattern in ["direct/", "direct/a.x+b.x"] {
        assert_fails(me.put_grant(grant(&p, "", pattern, &["read"])), "invalid", "field");
    }
}

/// board.md §2.2, §9.3: a direct channel is its members' only, whatever the grants: a non-member with every verb on
/// `*` (and the person, with `manage` by the default) can neither read nor post in it, and `ExplainGrant` says
/// `direct` decided; its members read, post and label in it.
#[test]
fn direct_channels_are_members_only_whatever_the_grants() {
    let b = board_or_skip!("core", "grants", "direct");
    let me = b.person();
    let p = me.actor().principal;
    me.put_grant(grant(&p, "jx", "*", ALL)).expect("jx: everything on `*`");
    let (fx, gx, jx) = (b.agent("fx"), b.agent("gx"), b.agent("jx"));
    let ch = direct_channel(&[&fx.actor(), &gx.actor()]);
    let start = me.now().cursor;
    let it = fx.say(&ch, "between us");
    assert!(read_channel(&gx, &ch).is_ok(), "a member reads it");
    assert!(gx.label(pb::LabelRequest { item: it.id.clone(), set: [("seen".to_string(), "1".to_string())].into(), ..Default::default() }).is_ok());
    for (who, b) in [("jx", &jx), ("the person", &me)] {
        assert_fails(read_channel(b, &ch), "forbidden", "");
        assert_fails(b.post(&ch, note("let me in")), "forbidden", "");
        let w = b.wait(pb::WaitRequest { cursor: Some(start.clone()), filter: None, timeout_ms: Some(10), limit: Some(1000) }).expect("Wait");
        assert!(w.events.iter().all(|e| e.channel.as_deref() != Some(ch.as_str())), "{who}: {:?}", types_of(&w.events));
    }
    for (profile, verb) in [(Some("jx"), "read"), (None, "read"), (None, "manage")] {
        let e = me.explain(&p, profile, &ch, verb);
        assert_eq!((e.allowed, e.decided_by.as_str()), (false, "direct"), "{profile:?} {verb}: {e:?}");
    }
    assert!(me.explain(&p, Some("fx"), &ch, "post").allowed, "a member");
}
