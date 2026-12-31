//! The dead-pair filter in the repeater: flood requests held and released over hours of uptime,
//! the `filter` CLI through the console and as a remote command, the save cadence and the file,
//! and replies that come in over a bridge.

use super::*;
use crate::datastore::paths::FILTER;

const MIN: u32 = 60_000;

/// A flood `REQ` from `src` to `dst`; `n` makes the packet distinct (the seen table keeps hashes).
fn flood_req(dst: u8, src: u8, n: u8) -> Vec<u8> {
    let mut body = vec![dst, src];
    body.extend((0..24u8).map(|i| i.wrapping_mul(7).wrapping_add(n)));
    build(ROUTE_TYPE_FLOOD, PAYLOAD_TYPE_REQ, None, &[], &body)
}

/// A direct `RESPONSE` from `target` to `requester` (a reply the repeater overhears).
fn overheard_reply(requester: u8, target: u8) -> Vec<u8> {
    let mut body = vec![requester, target];
    body.extend((0..24u8).map(|i| i ^ 0x5A));
    build(ROUTE_TYPE_DIRECT, PAYLOAD_TYPE_RESPONSE, None, &[], &body)
}

/// Moves the node's uptime to `minute` and injects `frame`; true if it was forwarded.
fn send_at(w: &mut World, minute: u32, frame: &[u8]) -> bool {
    w.t = minute * MIN;
    w.run(1);
    let t = w.t;
    w.inject(0, frame);
    w.run(800);
    // The node's own adverts are not the packet.
    let ty = World::type_of(frame);
    w.frames_from(0, t)
        .iter()
        .any(|a| World::type_of(&a.2) == ty)
}

fn hear_at(w: &mut World, minute: u32, frame: &[u8]) {
    w.t = minute * MIN;
    w.run(1);
    w.inject(0, frame);
    w.run(20);
}

/// The reply of a console command, without the console's arrow.
fn say(w: &mut World, line: &str) -> std::string::String {
    let out = console(w, 0, line);
    let at = out.find("  -> ").map_or(out.len(), |i| i + 5);
    std::string::ToString::to_string(out[at..].trim_end())
}

fn world() -> World {
    let mut w = World::new(vec![Node::new(1)]);
    w.run(2);
    w
}

/// An unrelated hash for the pair's target and requester, never this node's.
fn others(w: &World) -> (u8, u8) {
    let me = me_hash(w);
    let a = if me == 0x80 { 0x81 } else { 0x80 };
    let b = if me == 0xB1 { 0xB2 } else { 0xB1 };
    (a, b)
}

#[test]
fn a_dead_pair_is_held_to_one_request_an_hour() {
    let mut w = world();
    let (dst, src) = others(&w);
    let mut got = Vec::new();
    for i in 0..13u32 {
        got.push(send_at(&mut w, 1 + i * 15, &flood_req(dst, src, i as u8)));
    }
    // Eight forwarded over 105 minutes; the next ones find the pair dead with a forward 15
    // minutes ago, and are held until an hour has passed since the last forward.
    let t = true;
    let f = false;
    assert_eq!(got, [t, t, t, t, t, t, t, t, f, f, f, t, f]);
    assert_eq!(
        say(&mut w, "filter"),
        "> on, pairs 1/128, dead 1, refused req:4 anon:0, probes 1, timed out 0, sweepers on 0, \
         refused 0"
    );
    assert_eq!(
        say(&mut w, "filter dead"),
        std::format!("> {src:02x}>{dst:02x} r4 0m")
    );
    // The rate is the hourly-halved request count over two.
    let top = say(&mut w, "filter top");
    assert!(
        top.starts_with(&std::format!("> {src:02x}>{dst:02x} ")),
        "{top}"
    );
    assert!(top.ends_with("/h dead"), "{top}");
}

#[test]
fn a_reply_from_the_target_ends_the_hold_even_when_the_repeater_only_overhears_it() {
    let mut w = world();
    let (dst, src) = others(&w);
    for i in 0..11u32 {
        send_at(&mut w, 1 + i * 15, &flood_req(dst, src, i as u8));
    }
    assert!(!send_at(&mut w, 165, &flood_req(dst, src, 100)));
    hear_at(&mut w, 166, &overheard_reply(src, dst));
    assert!(send_at(&mut w, 167, &flood_req(dst, src, 101)));
    assert_eq!(
        say(&mut w, "filter dead"),
        "> (none)",
        "the pair is alive again"
    );
}

#[test]
fn off_keeps_learning_and_only_stops_holding() {
    let mut w = world();
    let (dst, src) = others(&w);
    assert_eq!(say(&mut w, "filter off"), "OK - filter off");
    assert_eq!(w.nodes[0].role.prefs().fwd_filter, 0);
    // Off is a pref, so it is saved with the prefs.
    assert!(w.fx.iter().any(|(_, f)| f.save.contains(SaveMask::PREFS)));
    for i in 0..12u32 {
        assert!(send_at(&mut w, 1 + i * 15, &flood_req(dst, src, i as u8)));
    }
    assert!(say(&mut w, "filter").starts_with("> off, pairs 1/128, dead 1, refused req:0"));
    assert_eq!(say(&mut w, "filter on"), "OK - filter on");
    // Switched on, it acts on what it learned (the last forward was 15 minutes ago).
    assert!(!send_at(&mut w, 190, &flood_req(dst, src, 50)));
    assert_eq!(say(&mut w, "filter off"), "OK - filter off");
    assert_eq!(say(&mut w, "filter off"), "OK - filter off");
}

#[test]
fn requests_to_the_repeater_itself_are_never_tracked_or_held() {
    let mut w = world();
    let me = me_hash(&w);
    let (_, src) = others(&w);
    for i in 0..20u32 {
        send_at(&mut w, 1 + i * 15, &flood_req(me, src, i as u8));
    }
    assert!(say(&mut w, "filter").starts_with("> on, pairs 0/128, dead 0, refused req:0"));
}

#[test]
fn only_flood_requests_are_held_other_floods_always_pass() {
    let mut w = world();
    let (dst, src) = others(&w);
    for i in 0..12u32 {
        send_at(&mut w, 1 + i * 15, &flood_req(dst, src, i as u8));
    }
    assert!(!send_at(&mut w, 190, &flood_req(dst, src, 60)));
    // A channel message, a flood text message to the same target, and an advert still go.
    let grp = |n: u8| {
        build(
            ROUTE_TYPE_FLOOD,
            PAYLOAD_TYPE_GRP_TXT,
            None,
            &[],
            &[
                0x11, n, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18,
            ],
        )
    };
    assert!(send_at(&mut w, 190, &grp(1)));
    let mut txt = vec![dst, src];
    txt.extend_from_slice(&[9; 22]);
    let txt = build(ROUTE_TYPE_FLOOD, PAYLOAD_TYPE_TXT_MSG, None, &[], &txt);
    assert!(send_at(&mut w, 191, &txt));
    let ext = LocalIdentity::from_seed(&[41; 32]);
    assert!(send_at(
        &mut w,
        192,
        &signed_advert(&ext, ROUTE_TYPE_FLOOD, &[], b"x")
    ));
    // A direct request through this repeater is not a flood request.
    let me = me_hash(&w);
    let mut body = vec![dst, src];
    body.extend_from_slice(&[7; 24]);
    let direct = build(ROUTE_TYPE_DIRECT, PAYLOAD_TYPE_REQ, None, &[me], &body);
    assert!(send_at(&mut w, 193, &direct));
}

#[test]
fn filter_clear_forgets_pairs_and_counters_and_clear_stats_zeroes_the_counters() {
    let mut w = world();
    let (dst, src) = others(&w);
    for i in 0..12u32 {
        send_at(&mut w, 1 + i * 15, &flood_req(dst, src, i as u8));
    }
    assert!(say(&mut w, "filter").contains("refused req:3"));
    w.fx.clear();
    console(&mut w, 0, "clear stats");
    assert!(
        say(&mut w, "filter")
            .starts_with("> on, pairs 1/128, dead 1, refused req:0 anon:0, probes 0")
    );
    assert_eq!(say(&mut w, "filter clear"), "OK");
    assert!(w.fx.iter().any(|(_, f)| f.save.contains(SaveMask::FILTER)));
    assert_eq!(
        say(&mut w, "filter"),
        "> on, pairs 0/128, dead 0, refused req:0 anon:0, probes 0, timed out 0, sweepers on 0, \
         refused 0"
    );
    assert_eq!(
        say(&mut w, "filter nonsense"),
        "Err - filter [on|off|status|dead|top|clear|sweepers on|off]"
    );
    assert_eq!(say(&mut w, "filter  top "), "> (none)");
}

#[test]
fn a_remote_admin_gets_the_same_replies_with_the_request_tag() {
    let (mut w, c) = world_with_client();
    let rep = w.nodes[0].pub_key();
    w.run(2);
    admin_login(&mut w, 0, &c, 100);
    let t = w.t;
    w.inject(0, &c.txt(&rep, 300, TXT_TYPE_CLI_DATA, "ab|filter dead"));
    w.run(1_000);
    let r = replies_to(&w, 0, &c, t);
    assert_eq!(c_str(&r[0].1[5..]), b"ab|> (none)");
    let t = w.t;
    w.inject(0, &c.txt(&rep, 301, TXT_TYPE_CLI_DATA, "filter off"));
    w.run(1_000);
    assert_eq!(
        c_str(&replies_to(&w, 0, &c, t)[0].1[5..]),
        b"OK - filter off"
    );
    assert_eq!(w.nodes[0].role.prefs().fwd_filter, 0);
}

// ---- Sweepers ----

/// One request from `src` to each of 16 targets, 10 minutes apart from minute 1: a sweeper.
fn sweep(w: &mut World, src: u8) -> u8 {
    let me = me_hash(w);
    let mut targets = (1..=255u8).filter(|&d| d != me);
    for i in 0..16u32 {
        let dst = targets.next().unwrap();
        assert!(send_at(w, 1 + i * 10, &flood_req(dst, src, i as u8)));
    }
    targets.next().unwrap()
}

#[test]
fn a_sweeper_is_held_and_its_refusal_gives_the_token_back() {
    let mut w = world();
    let (_, src) = others(&w);
    let next = sweep(&mut w, src);
    // The last forward was at minute 151. 25 requests of one kind, more than the rate
    // limiter's burst of 20: all reach the filter only if each refusal gives its token back.
    at_minute(&mut w, 161);
    for n in 100..125u8 {
        assert!(!send_now(&mut w, &flood_req(next, src, n)), "{n}");
    }
    assert_eq!(
        say(&mut w, "filter"),
        "> on, pairs 17/128, dead 0, refused req:0 anon:0, probes 0, timed out 0, sweepers on 1, \
         refused 25"
    );
    assert_eq!(
        say(&mut w, "filter dead"),
        std::format!("> {src:02x}>* u41 0m")
    );
    assert!(say(&mut w, "filter rate").ends_with("refused req:0 anon:0"));
    // An hour after the last forward one passes again.
    assert!(send_at(&mut w, 212, &flood_req(next, src, 200)));
    // clear stats zeroes the refusals; the sweeper stays one.
    console(&mut w, 0, "clear stats");
    assert!(say(&mut w, "filter").ends_with("sweepers on 1, refused 0"));
}

#[test]
fn the_sweeper_switch_is_a_pref_of_its_own() {
    let mut w = world();
    let (_, src) = others(&w);
    w.fx.clear();
    assert_eq!(say(&mut w, "filter sweepers on"), "OK - sweepers on");
    assert!(
        !w.fx.iter().any(|(_, f)| f.save.contains(SaveMask::PREFS)),
        "already on"
    );
    assert_eq!(say(&mut w, "filter sweepers off"), "OK - sweepers off");
    assert!(w.fx.iter().any(|(_, f)| f.save.contains(SaveMask::PREFS)));
    let prefs = w.nodes[0].role.prefs();
    assert_eq!((prefs.fwd_filter, prefs.fwd_sweep), (1, 0));
    let next = sweep(&mut w, src);
    assert!(send_at(&mut w, 161, &flood_req(next, src, 100)));
    assert!(say(&mut w, "filter").ends_with("sweepers off 1, refused 0"));
    // Switched on again, it acts on what it learned.
    assert_eq!(say(&mut w, "filter sweepers on"), "OK - sweepers on");
    assert!(!send_at(&mut w, 162, &flood_req(next, src, 101)));
    assert_eq!(w.nodes[0].role.prefs().fwd_sweep, 1);
}

// ---- The request rate limiter ----

/// Injects `frame` now, without moving the clock; true if it was forwarded.
fn send_now(w: &mut World, frame: &[u8]) -> bool {
    let t = w.t;
    w.inject(0, frame);
    w.run(800);
    let ty = World::type_of(frame);
    w.frames_from(0, t)
        .iter()
        .any(|a| World::type_of(&a.2) == ty)
}

fn at_minute(w: &mut World, minute: u32) {
    w.t = minute * MIN;
    w.run(1);
}

/// A flood `ANON_REQ` to `dst` from the sender key prefix `key`, one hop (`hop`) on its path,
/// 51 bytes; `n` makes the packet distinct.
fn flood_anon(dst: u8, key: [u8; 4], hop: u8, n: u8) -> Vec<u8> {
    let mut body = vec![dst, key[0], key[1], key[2], key[3]];
    body.extend((0..46u8).map(|i| i.wrapping_mul(5).wrapping_add(n)));
    build(ROUTE_TYPE_FLOOD, PAYLOAD_TYPE_ANON_REQ, None, &[hop], &body)
}

fn limit_tokens(w: &World) -> u8 {
    w.nodes[0].role.handler().req_limit.slot(0).tokens()
}

#[test]
fn a_burst_of_twenty_is_forwarded_and_the_rest_is_not() {
    let mut w = world();
    let (dst, src) = others(&w);
    let got: Vec<bool> = (0..25u8)
        .map(|i| send_now(&mut w, &flood_req(dst, src, i)))
        .collect();
    assert_eq!(got.iter().filter(|&&g| g).count(), 20, "{got:?}");
    assert!(got[..20].iter().all(|&g| g));
    assert_eq!(
        say(&mut w, "filter rate"),
        "> on, keys 1/32, refused req:5 anon:0"
    );
    // The dead-pair filter only saw what was forwarded.
    assert_eq!(w.nodes[0].role.handler().dead_pair.slot(0).streak, 20);
    // 30 seconds buy one more.
    w.t += 30_000;
    assert!(send_now(&mut w, &flood_req(dst, src, 100)));
    assert!(!send_now(&mut w, &flood_req(dst, src, 101)));
}

#[test]
fn off_tracks_nothing_and_forwards_everything() {
    let mut w = world();
    let (dst, src) = others(&w);
    assert_eq!(say(&mut w, "filter rate off"), "OK - rate limit off");
    assert_eq!(w.nodes[0].role.prefs().req_limit, 0);
    assert!(w.fx.iter().any(|(_, f)| f.save.contains(SaveMask::PREFS)));
    for i in 0..25u8 {
        assert!(send_now(&mut w, &flood_req(dst, src, i)));
    }
    assert_eq!(
        say(&mut w, "filter rate"),
        "> off, keys 0/32, refused req:0 anon:0"
    );
    assert_eq!(w.nodes[0].role.handler().req_limit.num_used(), 0);
    // On again: a fresh table, nothing remembered.
    w.fx.clear();
    assert_eq!(say(&mut w, "filter rate on"), "OK - rate limit on");
    assert!(w.fx.iter().any(|(_, f)| f.save.contains(SaveMask::PREFS)));
    w.fx.clear();
    assert_eq!(say(&mut w, "filter rate on"), "OK - rate limit on");
    assert!(
        !w.fx.iter().any(|(_, f)| f.save.contains(SaveMask::PREFS)),
        "nothing changed, nothing saved"
    );
    assert!(send_now(&mut w, &flood_req(dst, src, 200)));
    assert_eq!(w.nodes[0].role.handler().req_limit.num_used(), 1);
}

#[test]
fn a_remote_admin_runs_filter_rate_with_the_request_tag() {
    let (mut w, c) = world_with_client();
    let rep = w.nodes[0].pub_key();
    w.run(2);
    admin_login(&mut w, 0, &c, 100);
    let t = w.t;
    w.inject(0, &c.txt(&rep, 300, TXT_TYPE_CLI_DATA, "ab|filter rate"));
    w.run(1_000);
    let r = replies_to(&w, 0, &c, t);
    assert_eq!(
        c_str(&r[0].1[5..]),
        b"ab|> on, keys 0/32, refused req:0 anon:0"
    );
    let t = w.t;
    w.inject(0, &c.txt(&rep, 301, TXT_TYPE_CLI_DATA, "filter rate off"));
    w.run(1_000);
    assert_eq!(
        c_str(&replies_to(&w, 0, &c, t)[0].1[5..]),
        b"OK - rate limit off"
    );
    assert_eq!(w.nodes[0].role.prefs().req_limit, 0);
}

#[test]
fn a_request_another_rule_refuses_costs_no_token() {
    let mut w = world();
    let (dst, src) = others(&w);
    // Two floods a minute per source: the flood filter refuses the rest.
    console(&mut w, 0, "set flood.rate 2");
    let got: Vec<bool> = (0..10u8)
        .map(|i| send_now(&mut w, &flood_req(dst, src, i)))
        .collect();
    assert_eq!(got.iter().filter(|&&g| g).count(), 2, "{got:?}");
    assert_eq!(
        limit_tokens(&w),
        18,
        "only the two it let through were booked"
    );
    assert!(say(&mut w, "filter rate").contains("refused req:0"));
}

#[test]
fn a_dead_pair_refusal_gives_its_token_back() {
    let mut w = world();
    let (dst, src) = others(&w);
    let mut got = Vec::new();
    for i in 0..13u32 {
        got.push(send_at(&mut w, 1 + i * 15, &flood_req(dst, src, i as u8)));
    }
    let (t, f) = (true, false);
    assert_eq!(got, [t, t, t, t, t, t, t, t, f, f, f, t, f]);
    // The last request was held by the dead-pair filter, and the bucket is as full as it was.
    assert_eq!(limit_tokens(&w), 20);
    assert!(say(&mut w, "filter rate").ends_with("refused req:0 anon:0"));
}

#[test]
fn a_dropped_request_does_not_burn_the_dead_pairs_probe() {
    let mut w = world();
    let (dst, _) = others(&w);
    let hop = 0x77;
    let victim = [0x31, 0x32, 0x33, 0x34];
    // Eight unanswered logins 15 minutes apart: dead once the span is long enough.
    for i in 0..8u32 {
        assert!(send_at(
            &mut w,
            1 + i * 15,
            &flood_anon(dst, victim, hop, i as u8)
        ));
    }
    // 60 minutes after the last forward the pair is due its probe. Other clients behind the
    // same first hop use up the bucket of the class just before.
    at_minute(&mut w, 170);
    for i in 0..20u8 {
        assert!(send_now(
            &mut w,
            &flood_anon(dst, [0x50, i, 0, 0], hop, 100 + i)
        ));
    }
    assert!(!send_now(&mut w, &flood_anon(dst, victim, hop, 50)));
    assert_eq!(w.nodes[0].role.handler().dead_pair.probes(), 0);
    // A minute on the bucket has a token again: the probe is still there to be used.
    at_minute(&mut w, 171);
    assert!(send_now(&mut w, &flood_anon(dst, victim, hop, 51)));
    assert_eq!(w.nodes[0].role.handler().dead_pair.probes(), 1);
    assert!(!send_now(&mut w, &flood_anon(dst, victim, hop, 52)));
}

#[test]
fn an_answered_three_second_poller_is_still_throttled() {
    let mut w = world();
    let (dst, src) = others(&w);
    let mut passed = 0;
    // Ten minutes of one login every 3 s, each answered (so never a dead pair).
    for i in 0..200u32 {
        w.t = 1_000 + i * 3_000;
        w.run(1);
        passed += usize::from(send_now(
            &mut w,
            &flood_anon(dst, [src, 1, 2, 3], 0x77, i as u8),
        ));
        hear_at_now(&mut w, &overheard_reply(src, dst));
    }
    // The burst, and then one a refill period.
    assert!((38..=42).contains(&passed), "passed {passed}");
}

fn hear_at_now(w: &mut World, frame: &[u8]) {
    w.inject(0, frame);
    w.run(20);
}

/// Applies what the role asked to save, as the platform does, and boots a new node on the volume.
fn restart(mut w: World) -> World {
    let mut node = w.nodes.pop().unwrap();
    let mask = w.fx.iter().fold(SaveMask::NONE, |m, f| m | f.1.save);
    let step = Step {
        save: mask,
        ..Step::default()
    };
    let rep = block_on(perform(&mut node.role, &step, &mut node.store));
    assert_eq!(rep.save, Ok(()));
    let store = core::mem::take(&mut node.store);
    let mut w2 = World::new(vec![Node::boot_on(1234, store, 0).0]);
    w2.run(2);
    w2
}

fn filter_saves(w: &World) -> usize {
    w.fx.iter()
        .filter(|(_, f)| f.save.contains(SaveMask::FILTER))
        .count()
}

#[test]
fn the_table_survives_a_restart_with_its_ages() {
    let mut w = world();
    let (dst, src) = others(&w);
    for i in 0..12u32 {
        send_at(&mut w, 1 + i * 15, &flood_req(dst, src, i as u8));
    }
    // Run on until the save for the death is due (a minute after it), and a little more.
    w.t += 2 * MIN;
    w.run(2);
    assert!(filter_saves(&w) >= 1, "the death is saved within a minute");
    let before = say(&mut w, "filter dead");
    assert!(
        before.starts_with(&std::format!("> {src:02x}>{dst:02x} r")),
        "{before}"
    );
    let mut w2 = restart(w);
    // The restart is 1 minute of uptime later in the table's own clock: the age is kept.
    assert_eq!(say(&mut w2, "filter dead"), before);
    assert_eq!(
        say(&mut w2, "filter"),
        "> on, pairs 1/128, dead 1, refused req:0 anon:0, probes 0, timed out 0, sweepers on 0, \
         refused 0"
    );
    // Still held after the restart, 5 minutes after a forward that was 20 minutes ago.
    assert!(!send_at(&mut w2, 5, &flood_req(dst, src, 99)));
}

#[test]
fn saves_follow_zephcores_cadence() {
    let mut w = world();
    let (dst, src) = others(&w);
    w.fx.clear();
    // Ordinary traffic that kills nothing: nothing is written for 6 hours.
    for i in 0..4u32 {
        send_at(&mut w, 1 + i * 15, &flood_req(dst, src, i as u8));
    }
    for h in 1..=5u32 {
        w.t = h * 60 * MIN + 30_000;
        w.run(2);
    }
    assert_eq!(filter_saves(&w), 0, "no write before the first 6 hours");
    // The hourly tick after 6 hours writes the change once.
    w.t = 6 * 60 * MIN + 30_000;
    w.run(2);
    w.t += MIN;
    w.run(2);
    assert_eq!(filter_saves(&w), 1);
    // Idle hours with nothing changed write nothing more (the rates only decay once).
    for h in 7..=11u32 {
        w.t = h * 60 * MIN + 30_000;
        w.run(2);
    }
    assert!(filter_saves(&w) <= 2, "{}", filter_saves(&w));
}

#[test]
fn the_file_is_zephcores_and_a_junk_file_is_rewritten_empty() {
    let mut w = world();
    let (dst, src) = others(&w);
    for i in 0..3u32 {
        send_at(&mut w, 1 + i * 20, &flood_req(dst, src, i as u8));
    }
    let w2 = {
        w.fx.push((
            0,
            Effects {
                save: SaveMask::FILTER,
                ..Effects::NONE
            },
        ));
        restart(w)
    };
    let file = w2.nodes[0].store.get(FILTER).expect("written").to_vec();
    assert_eq!(file.len(), HDR_SIZE_TEST + REC_SIZE_TEST);
    assert_eq!(&file[..4], &[b'F', 3, 1, 0]);
    assert_eq!(&file[4..9], &[src, 0, 0, 0, dst]);

    // A file in any other format is replaced by an empty table at boot, once.
    let mut store = configured_store();
    store.put(FILTER, b"F\x01\0\0\0\0").unwrap();
    let (n, _) = Node::boot_on(5, store, 0);
    assert_eq!(n.store.get(FILTER).unwrap(), [b'F', 3, 0, 0]);
    // No file at all: none is written until there is something to say.
    let (n, _) = Node::boot_on(5, configured_store(), 0);
    assert!(n.store.get(FILTER).is_none());
}

const HDR_SIZE_TEST: usize = crate::ext::dead_pair::HDR_SIZE;
const REC_SIZE_TEST: usize = crate::ext::dead_pair::REC_SIZE;

/// A stored table of `count` records as the header says, with `bytes` of record data.
fn stored(count: u8, bytes: usize) -> Vec<u8> {
    let mut v = vec![b'F', 3, count, 0];
    for i in 0..bytes {
        v.push(if i % 15 == 0 { 7 } else { 0 });
    }
    v
}

fn load_file(
    file: &[u8],
) -> (
    super::super::filter_store::Loaded,
    crate::ext::dead_pair::DeadPairFilter,
) {
    use super::super::filter_store::load;
    let mut s = Store::new();
    s.put(FILTER, file).unwrap();
    let mut f = crate::ext::dead_pair::DeadPairFilter::default();
    let got = block_on(load(&mut f, &mut s, 0));
    (got, f)
}

#[test]
fn a_file_cut_off_is_unusable_mid_record_and_at_a_record_boundary() {
    use super::super::filter_store::Loaded;
    // Whole: two records, as the header says.
    let (got, f) = load_file(&stored(2, 2 * REC_SIZE_TEST));
    assert_eq!((got, f.num_used()), (Loaded::Table, 2));
    // Cut in the middle of the second record.
    let (got, f) = load_file(&stored(2, REC_SIZE_TEST + 7));
    assert_eq!((got, f.num_used()), (Loaded::Unusable, 0));
    // Cut exactly after the first record: the header still promises two.
    let (got, f) = load_file(&stored(2, REC_SIZE_TEST));
    assert_eq!((got, f.num_used()), (Loaded::Unusable, 0));
    // Cut inside the header, and longer than the header says.
    let (got, f) = load_file(&[b'F', 3, 1]);
    assert_eq!((got, f.num_used()), (Loaded::Unusable, 0));
    let (got, f) = load_file(&stored(1, 2 * REC_SIZE_TEST));
    assert_eq!((got, f.num_used()), (Loaded::Unusable, 0));
}

#[test]
fn a_version_2_file_is_not_read_and_is_rewritten_empty_at_boot() {
    use super::super::filter_store::Loaded;
    // A whole, well-formed version 2 table of one pair.
    let mut v2 = stored(1, REC_SIZE_TEST);
    v2[1] = 2;
    let (got, f) = load_file(&v2);
    assert_eq!((got, f.num_used()), (Loaded::Unusable, 0));
    let mut store = configured_store();
    store.put(FILTER, &v2).unwrap();
    let (n, _) = Node::boot_on(5, store, 0);
    assert_eq!(n.store.get(FILTER).unwrap(), [b'F', 3, 0, 0]);
}

#[test]
fn a_cut_off_file_is_rewritten_empty_at_boot() {
    let mut store = configured_store();
    store.put(FILTER, &stored(2, REC_SIZE_TEST + 7)).unwrap();
    let (n, _) = Node::boot_on(5, store, 0);
    assert_eq!(n.store.get(FILTER).unwrap(), [b'F', 3, 0, 0]);
}
