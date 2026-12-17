//! The twin guard in the repeater: a damaged copy of a forwarded flood is not forwarded, and
//! the `twin.guard` CLI.

use super::*;

/// A flood `TXT_MSG` of 24 payload bytes; `n` makes the message distinct.
fn flood_txt(n: u8) -> Vec<u8> {
    let mut body = vec![0x31, 0x32];
    body.extend((0..22u8).map(|i| i.wrapping_mul(11).wrapping_add(n)));
    build(ROUTE_TYPE_FLOOD, PAYLOAD_TYPE_TXT_MSG, None, &[], &body)
}

/// The same frame with its last payload byte damaged in two bits.
fn damaged(frame: &[u8]) -> Vec<u8> {
    let mut f = frame.to_vec();
    *f.last_mut().unwrap() ^= 0x30;
    f
}

/// The same frame with its last payload byte changed by `x`.
fn damaged_by(frame: &[u8], x: u8) -> Vec<u8> {
    let mut f = frame.to_vec();
    *f.last_mut().unwrap() ^= x;
    f
}

/// Injects `frame` and returns whether the node forwarded it.
fn offer(w: &mut World, frame: &[u8]) -> bool {
    let t = w.t;
    w.inject(0, frame);
    w.run(800);
    w.frames_from(0, t)
        .iter()
        .any(|a| World::type_of(&a.2) == World::type_of(frame))
}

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

/// Forwards `frame`, then hears it again from a neighbour: the forward has support 2.
fn forward_heard_twice(w: &mut World, frame: &[u8]) {
    assert!(offer(w, frame));
    assert!(!offer(w, frame), "a duplicate is not forwarded");
}

#[test]
fn a_damaged_copy_of_a_forward_heard_twice_is_not_forwarded() {
    let mut w = world();
    let a = flood_txt(1);
    assert_eq!(say(&mut w, "get twin.guard"), "> on, 0 refused");
    forward_heard_twice(&mut w, &a);
    assert!(!offer(&mut w, &damaged(&a)));
    assert_eq!(say(&mut w, "get twin.guard"), "> on, 1 refused");
    // An unrelated message still goes.
    assert!(offer(&mut w, &flood_txt(2)));
    assert_eq!(say(&mut w, "get twin.guard"), "> on, 1 refused");
}

#[test]
fn a_forward_heard_once_has_no_twins() {
    let mut w = world();
    let a = flood_txt(1);
    assert!(offer(&mut w, &a));
    // Our own copy may have been the damaged one: the genuine one must pass.
    assert!(offer(&mut w, &damaged(&a)));
    assert_eq!(say(&mut w, "get twin.guard"), "> on, 0 refused");
}

#[test]
fn a_twin_after_the_window_is_forwarded() {
    let mut w = world();
    let a = flood_txt(1);
    forward_heard_twice(&mut w, &a);
    w.t += 60_000;
    assert!(offer(&mut w, &damaged(&a)));
}

#[test]
fn off_forwards_twins_and_default_turns_it_on() {
    let mut w = world();
    let a = flood_txt(1);
    forward_heard_twice(&mut w, &a);
    assert_eq!(say(&mut w, "set twin.guard off"), "OK");
    assert_eq!(w.nodes[0].role.prefs().twin_guard, 0);
    assert!(w.fx.iter().any(|(_, f)| f.save.contains(SaveMask::PREFS)));
    assert_eq!(say(&mut w, "get twin.guard"), "> off, 0 refused");
    assert!(offer(&mut w, &damaged(&a)));
    // Off takes no notes: a message forwarded and heard twice while off is not remembered.
    let b = flood_txt(2);
    forward_heard_twice(&mut w, &b);
    assert_eq!(say(&mut w, "set twin.guard default"), "OK");
    assert_eq!(w.nodes[0].role.prefs().twin_guard, 1);
    assert_eq!(say(&mut w, "get twin.guard"), "> on, 0 refused");
    assert!(offer(&mut w, &damaged(&b)), "b was not noted while off");
    // The table is kept while off: `a`, noted while on, still has its twins refused.
    assert!(!offer(&mut w, &damaged_by(&a, 0x0C)));
    assert_eq!(say(&mut w, "get twin.guard"), "> on, 1 refused");
    assert_eq!(say(&mut w, "set twin.guard 0"), "OK");
    assert_eq!(say(&mut w, "set twin.guard 1"), "OK");
    assert_eq!(
        say(&mut w, "set twin.guard maybe"),
        "Error: must be on, off or default"
    );
    assert_eq!(w.nodes[0].role.prefs().twin_guard, 1);
}

#[test]
fn a_twin_just_inside_the_window_is_refused() {
    let mut w = world();
    let a = flood_txt(1);
    forward_heard_twice(&mut w, &a);
    // The forward was noted about 1.6 s before now (two offers of 800 ms): this is 59.9 s on.
    w.t += 58_300;
    assert!(!offer(&mut w, &damaged(&a)));
    assert_eq!(say(&mut w, "get twin.guard"), "> on, 1 refused");
}

#[test]
fn clear_stats_resets_the_refused_count() {
    let mut w = world();
    let a = flood_txt(1);
    forward_heard_twice(&mut w, &a);
    assert!(!offer(&mut w, &damaged(&a)));
    assert_eq!(say(&mut w, "get twin.guard"), "> on, 1 refused");
    assert_eq!(say(&mut w, "clear stats"), "(OK - stats reset)");
    assert_eq!(say(&mut w, "get twin.guard"), "> on, 0 refused");
}

// ---------------------------------------------------------------------------------------------
// With paths of 1-, 2- and 3-byte hashes: the order of the rules and the support rules
// ---------------------------------------------------------------------------------------------

const MIN: u32 = 60_000;

/// A frame of `ty` with a path of `hs`-byte hashes (`path` holds whole hashes).
fn build_hs(route: u8, ty: u8, hs: usize, path: &[u8], payload: &[u8]) -> Vec<u8> {
    let mut p = Packet::new();
    p.header = route | (ty << PH_TYPE_SHIFT);
    p.path_len = (((hs - 1) << 6) | (path.len() / hs)) as u8;
    p.path[..path.len()].copy_from_slice(path);
    p.payload[..payload.len()].copy_from_slice(payload);
    p.payload_len = payload.len() as u8;
    let mut buf = [0u8; MAX_TRANS_UNIT];
    let n = p.write_to(&mut buf);
    buf[..n].to_vec()
}

/// A hop hash of `hs` bytes that is not this node's, distinct for each `k`.
fn hop(key: Key, hs: usize, k: u8) -> Vec<u8> {
    let mut h = vec![0xC0 + k; hs];
    if h[..] == key[..hs] {
        h[0] ^= 0x40;
    }
    h
}

/// This node's own hash of `hs` bytes.
fn me(key: Key, hs: usize) -> Vec<u8> {
    key[..hs].to_vec()
}

/// A flood `REQ` between two other nodes over `path`; `n` makes it distinct.
fn req(key: Key, hs: usize, path: &[u8], n: u8) -> Vec<u8> {
    let me = key[0];
    let dst = if me == 0x80 { 0x81 } else { 0x80 };
    let src = if me == 0xB1 { 0xB2 } else { 0xB1 };
    let mut body = vec![dst, src];
    body.extend((0..24u8).map(|i| i.wrapping_mul(7).wrapping_add(n)));
    build_hs(ROUTE_TYPE_FLOOD, PAYLOAD_TYPE_REQ, hs, path, &body)
}

/// A flood `TXT_MSG` over `path`; `n` makes it distinct.
fn txt(hs: usize, path: &[u8], n: u8) -> Vec<u8> {
    let mut body = vec![0x31, 0x32];
    body.extend((0..22u8).map(|i| i.wrapping_mul(11).wrapping_add(n)));
    build_hs(ROUTE_TYPE_FLOOD, PAYLOAD_TYPE_TXT_MSG, hs, path, &body)
}

/// A reply the repeater overhears from a request's target.
fn overheard_reply(key: Key) -> Vec<u8> {
    let r = req(key, 1, &[], 0);
    let (dst, src) = (r[2], r[3]);
    let mut body = vec![src, dst];
    body.extend((0..24u8).map(|i| i ^ 0x5A));
    build(ROUTE_TYPE_DIRECT, PAYLOAD_TYPE_RESPONSE, None, &[], &body)
}

fn at_minute(w: &mut World, minute: u32) {
    w.t = minute * MIN;
    w.run(1);
}

fn refused(w: &mut World) -> std::string::String {
    say(w, "get twin.guard")
}

/// Hears `frame` without forwarding it (a duplicate or a refused packet): 20 ms.
fn hear(w: &mut World, frame: &[u8]) {
    w.inject(0, frame);
    w.run(20);
}

/// The node's first key bytes (the longest hash is 3).
type Key = [u8; 3];

fn key(w: &World) -> Key {
    let p = w.nodes[0].pub_key().pub_key;
    [p[0], p[1], p[2]]
}

const SIZES: [usize; 3] = [1, 2, 3];

#[test]
fn a_flood_the_dead_pair_filter_refuses_is_not_recorded() {
    for hs in SIZES {
        let mut w = world();
        let k = key(&w);
        let a = hop(k, hs, 0);
        for i in 0..8u32 {
            at_minute(&mut w, 1 + i * 15);
            assert!(offer(&mut w, &req(k, hs, &a, i as u8)), "hs {hs} i {i}");
        }
        at_minute(&mut w, 121);
        let x = req(k, hs, &a, 100);
        assert!(!offer(&mut w, &x), "the dead pair holds it (hs {hs})");
        // Heard again from a neighbour: it would be support, had it been recorded.
        hear(&mut w, &req(k, hs, &hop(k, hs, 1), 100));
        // The target answers: the pair lives again.
        let reply = overheard_reply(k);
        hear(&mut w, &reply);
        assert!(offer(&mut w, &damaged(&x)), "hs {hs}");
        assert_eq!(refused(&mut w), "> on, 0 refused");
    }
}

#[test]
fn a_flood_the_request_limiter_refuses_is_not_recorded() {
    for hs in SIZES {
        let mut w = world();
        let k = key(&w);
        let a = hop(k, hs, 0);
        // The bucket holds 20 and refills one in 30 s.
        for i in 0..20u8 {
            assert!(offer(&mut w, &req(k, hs, &a, i)), "hs {hs} i {i}");
        }
        let x = req(k, hs, &a, 100);
        assert!(!offer(&mut w, &x), "no token left (hs {hs})");
        hear(&mut w, &req(k, hs, &hop(k, hs, 1), 100));
        // A token is back, and the forward would have been noted 31 s ago, inside the window.
        w.t += 31_000;
        assert!(offer(&mut w, &damaged(&x)), "hs {hs}");
        assert_eq!(refused(&mut w), "> on, 0 refused");
    }
}

#[test]
fn a_flood_the_flood_rate_rule_refuses_is_not_recorded() {
    for hs in SIZES {
        let mut w = world();
        let k = key(&w);
        console(&mut w, 0, "set flood.rate 2");
        let a = hop(k, hs, 0);
        let t0 = w.t;
        assert!(offer(&mut w, &req(k, hs, &a, 1)));
        assert!(offer(&mut w, &req(k, hs, &a, 2)));
        let x = req(k, hs, &a, 100);
        assert!(!offer(&mut w, &x), "over two a minute (hs {hs})");
        hear(&mut w, &req(k, hs, &hop(k, hs, 1), 100));
        // The next window opens 60 s after the first packet; the forward, had it happened,
        // would be noted a few seconds after that first packet, inside the twin window.
        w.t = t0 + 61_000;
        assert!(offer(&mut w, &damaged(&x)), "hs {hs}");
        assert_eq!(refused(&mut w), "> on, 0 refused");
    }
}

#[test]
fn a_refused_twin_spends_no_token_and_is_no_request_of_its_pair() {
    for hs in SIZES {
        let mut w = world();
        let k = key(&w);
        let a = hop(k, hs, 0);
        let x = req(k, hs, &a, 1);
        assert!(offer(&mut w, &x));
        hear(&mut w, &req(k, hs, &hop(k, hs, 1), 1));
        let tokens = w.nodes[0].role.handler().req_limit.slot(0).tokens();
        let pair = say(&mut w, "filter top");
        let status = say(&mut w, "filter");
        // More twins than the bucket holds.
        for k in 1..=25u8 {
            assert!(!offer(&mut w, &damaged_by(&x, k)), "hs {hs} k {k}");
        }
        assert_eq!(refused(&mut w), "> on, 25 refused");
        assert_eq!(
            w.nodes[0].role.handler().req_limit.slot(0).tokens(),
            tokens,
            "no token spent (hs {hs})"
        );
        assert_eq!(say(&mut w, "filter top"), pair, "no request counted");
        assert_eq!(say(&mut w, "filter"), status);
        assert!(say(&mut w, "filter rate").contains("refused req:0"));
        // The bucket is intact: another request of the class still goes.
        assert!(offer(&mut w, &req(k, hs, &a, 2)), "hs {hs}");
    }
}

#[test]
fn a_copy_that_came_back_through_this_node_adds_no_support() {
    for hs in SIZES {
        let mut w = world();
        let k = key(&w);
        let a = hop(k, hs, 0);
        let b = hop(k, hs, 1);
        let back = [me(k, hs), b.clone()].concat();
        // Forwarded, then heard once through us: support stays 1.
        let x = txt(hs, &a, 1);
        assert!(offer(&mut w, &x));
        hear(&mut w, &txt(hs, &back, 1));
        assert!(offer(&mut w, &damaged(&x)), "hs {hs}");
        // The same with a copy heard on a path without us: support 2, the twin is refused.
        let y = txt(hs, &a, 2);
        assert!(offer(&mut w, &y));
        hear(&mut w, &txt(hs, &b, 2));
        assert!(!offer(&mut w, &damaged(&y)), "hs {hs}");
        assert_eq!(refused(&mut w), "> on, 1 refused");
    }
}

#[test]
fn a_forward_that_carried_this_node_starts_with_no_support() {
    for hs in SIZES {
        let mut w = world();
        let k = key(&w);
        // One of ours in a path is a loop to `loop.detect` moderate for 2- and 3-byte hashes.
        console(&mut w, 0, "set loop.detect off");
        let a = hop(k, hs, 0);
        let b = hop(k, hs, 1);
        let c = hop(k, hs, 2);
        let through_us = [me(k, hs), a.clone()].concat();
        // Forwarded with our hash already in its path: no support. One more copy makes 1.
        let x = txt(hs, &through_us, 1);
        assert!(offer(&mut w, &x), "hs {hs}");
        hear(&mut w, &txt(hs, &b, 1));
        assert!(offer(&mut w, &damaged(&x)), "hs {hs}");
        // Two more copies make 2: the twin is refused.
        let y = txt(hs, &through_us, 2);
        assert!(offer(&mut w, &y));
        hear(&mut w, &txt(hs, &b, 2));
        hear(&mut w, &txt(hs, &c, 2));
        assert!(!offer(&mut w, &damaged(&y)), "hs {hs}");
        assert_eq!(refused(&mut w), "> on, 1 refused");
    }
}
