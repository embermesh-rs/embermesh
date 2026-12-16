//! The request rate limiter: buckets, keys, eviction, the clock wrap, the `filter rate`
//! command and a fuzz of every packet shape.

use std::string::String as StdString;
use std::vec::Vec;

use meshcore::consts::{
    PAYLOAD_TYPE_ACK, PAYLOAD_TYPE_ADVERT, PAYLOAD_TYPE_GRP_TXT, PAYLOAD_TYPE_PATH,
    PAYLOAD_TYPE_RESPONSE, PAYLOAD_TYPE_TXT_MSG, PH_TYPE_SHIFT, ROUTE_TYPE_DIRECT,
    ROUTE_TYPE_FLOOD, ROUTE_TYPE_TRANSPORT_FLOOD,
};

use super::*;

const SELF: u8 = 0x42;

fn mk(ty: u8, route: u8, payload: &[u8], len: usize) -> Packet {
    let mut p = Packet::new();
    p.header = route | (ty << PH_TYPE_SHIFT);
    p.payload[..payload.len()].copy_from_slice(payload);
    p.payload_len = len as u8;
    p
}

fn req_len(dst: u8, src: u8, len: usize) -> Packet {
    mk(PAYLOAD_TYPE_REQ, ROUTE_TYPE_FLOOD, &[dst, src], len)
}

fn req(dst: u8, src: u8) -> Packet {
    req_len(dst, src, 20)
}

/// A flood `ANON_REQ` to `dst` with a path of `hops` (each `hs` bytes, the first `first`).
fn anon_path(dst: u8, hs: u8, first: &[u8], hops: u8, len: usize) -> Packet {
    let mut p = mk(
        PAYLOAD_TYPE_ANON_REQ,
        ROUTE_TYPE_FLOOD,
        &[dst, 9, 9, 9, 9],
        len,
    );
    p.path_len = ((hs - 1) << 6) | hops;
    p.path[..first.len()].copy_from_slice(first);
    p
}

fn anon(dst: u8, first: u8) -> Packet {
    anon_path(dst, 1, &[first], 1, 1 + PUB_KEY_SIZE + 18)
}

fn zero_hop(dst: u8) -> Packet {
    anon_path(dst, 1, &[], 0, 1 + PUB_KEY_SIZE + 18)
}

fn run(f: &mut ReqLimit, line: &str, now: u16, on: bool) -> (Cmd, StdString) {
    let mut out = String::<161>::new();
    let c = f.command(line.as_bytes(), &mut out, 161, now, on);
    (c, out.as_str().into())
}

/// Sends `p` `n` times from `*t`, `gap` seconds apart; the number refused.
fn send(f: &mut ReqLimit, p: &Packet, t: &mut u16, n: usize, gap: u16) -> usize {
    let mut refused = 0;
    for _ in 0..n {
        refused += usize::from(f.take(p, *t, SELF));
        *t = t.wrapping_add(gap);
    }
    refused
}

#[test]
fn size() {
    assert_eq!(core::mem::size_of::<Slot>(), 10);
    assert!(core::mem::size_of::<ReqLimit>() <= 340);
}

#[test]
fn a_burst_of_twenty_passes_then_the_rest_are_refused() {
    let mut f = ReqLimit::new();
    let p = req(0x80, 0xB1);
    let mut t = 100;
    assert_eq!(send(&mut f, &p, &mut t, 20, 0), 0);
    assert_eq!(send(&mut f, &p, &mut t, 5, 0), 5);
    assert_eq!(f.refused_req(), 5);
    assert_eq!(f.refused_anon(), 0);
    assert_eq!(f.num_limited(t), 1);
}

#[test]
fn a_token_comes_back_every_thirty_seconds() {
    let mut f = ReqLimit::new();
    let p = req(0x80, 0xB1);
    assert_eq!(send(&mut f, &p, &mut 0, 21, 0), 1);
    assert!(f.take(&p, 29, SELF), "29 s: still none");
    assert!(!f.take(&p, 30, SELF), "30 s: one");
    assert!(f.take(&p, 30, SELF));
    // The partial 29 s before were not lost: 59 s since the first refill is one more.
    assert!(f.take(&p, 59, SELF));
    assert!(!f.take(&p, 60, SELF));
    // Two periods at once give two.
    assert!(!f.take(&p, 120, SELF));
    assert!(!f.take(&p, 120, SELF));
    assert!(f.take(&p, 120, SELF));
}

#[test]
fn the_bucket_never_holds_more_than_the_burst() {
    let mut f = ReqLimit::new();
    let p = req(0x80, 0xB1);
    assert_eq!(send(&mut f, &p, &mut 0, 20, 0), 0);
    // A day later (inside one 16-bit lap): 20 and no more.
    assert_eq!(send(&mut f, &p, &mut 10_000, 25, 0), 5);
    // Idle less than a full refill: partly refilled, capped on the way.
    let mut g = ReqLimit::new();
    send(&mut g, &p, &mut 0, 20, 0);
    assert_eq!(send(&mut g, &p, &mut 599, 25, 0), 25 - 19);
}

#[test]
fn a_three_second_poller_gets_140_through_in_an_hour() {
    let mut f = ReqLimit::new();
    let mut passed = 0;
    for i in 0..1200u16 {
        let t = i * 3;
        // The client's key rotates; the key is not part of the class.
        let mut p = anon(0x80, 0x11);
        p.payload[1] = i as u8;
        p.payload[2] = (i >> 8) as u8;
        passed += usize::from(!f.take(&p, t, SELF));
    }
    assert!((138..=142).contains(&passed), "passed {passed}");
    assert_eq!(f.refused_anon() as usize, 1200 - passed);
}

#[test]
fn classes_are_independent() {
    let mut f = ReqLimit::new();
    let mut t = 0;
    let base = req(0x80, 0xB1);
    assert_eq!(send(&mut f, &base, &mut t, 25, 0), 5);
    // Another source, target or length has its own bucket.
    for p in [req(0x80, 0xB2), req(0x81, 0xB1), req_len(0x80, 0xB1, 21)] {
        assert_eq!(send(&mut f, &p, &mut t, 20, 0), 0);
    }
    // A REQ and an ANON_REQ do not share.
    assert_eq!(send(&mut f, &anon(0x80, 0xB1), &mut t, 20, 0), 0);
    // First hop, hash size and length separate ANON_REQ.
    let a = anon_path(0x80, 1, &[1], 1, 60);
    assert_eq!(send(&mut f, &a, &mut t, 25, 0), 5);
    for p in [
        anon_path(0x80, 1, &[2], 1, 60),
        anon_path(0x80, 1, &[1], 1, 61),
        anon_path(0x81, 1, &[1], 1, 60),
        anon_path(0x80, 2, &[1, 0], 1, 60),
        anon_path(0x80, 3, &[1, 0, 0], 1, 60),
        zero_hop(0x80),
    ] {
        assert_eq!(send(&mut f, &p, &mut t, 20, 0), 0, "{:?}", p.path_len);
    }
    // Only the first three bytes of a first hop count; hops and the rest of the path do not.
    let h4a = anon_path(0x80, 4, &[1, 2, 3, 4], 1, 60);
    let mut h4b = anon_path(0x80, 4, &[1, 2, 3, 9], 2, 60);
    h4b.path[4] = 7;
    assert_eq!(send(&mut f, &h4a, &mut t, 20, 0), 0);
    assert_eq!(send(&mut f, &h4b, &mut t, 5, 0), 5);
    // Zero hops merge neighbours: the sender key is not in the class.
    let mut z = zero_hop(0x80);
    z.payload[1] = 0x55;
    assert_eq!(send(&mut f, &z, &mut t, 5, 0), 5, "its bucket is spent");
}

#[test]
fn what_is_out_of_scope_is_never_refused_or_tracked() {
    let mut f = ReqLimit::new();
    let mut t = 0;
    let body = [0x80, 0xB1, 0, 0, 0, 0];
    let mut others = Vec::new();
    for ty in [
        PAYLOAD_TYPE_RESPONSE,
        PAYLOAD_TYPE_TXT_MSG,
        PAYLOAD_TYPE_PATH,
        PAYLOAD_TYPE_ACK,
        PAYLOAD_TYPE_GRP_TXT,
        PAYLOAD_TYPE_ADVERT,
    ] {
        others.push(mk(ty, ROUTE_TYPE_FLOOD, &body, 20));
    }
    // Direct routes, a short REQ, a short ANON_REQ.
    others.push(mk(PAYLOAD_TYPE_REQ, ROUTE_TYPE_DIRECT, &body, 20));
    others.push(mk(PAYLOAD_TYPE_ANON_REQ, ROUTE_TYPE_DIRECT, &body, 60));
    others.push(mk(PAYLOAD_TYPE_REQ, ROUTE_TYPE_FLOOD, &body, 1));
    others.push(mk(PAYLOAD_TYPE_REQ, ROUTE_TYPE_FLOOD, &body, 0));
    others.push(anon_path(0x80, 1, &[1], 1, PUB_KEY_SIZE));
    for p in &others {
        assert_eq!(send(&mut f, p, &mut t, 100, 0), 0);
    }
    assert_eq!(f.num_used(), 0);
    // A request for this node is not tracked either.
    assert_eq!(send(&mut f, &req(SELF, 0xB1), &mut t, 100, 0), 0);
    assert_eq!(send(&mut f, &anon(SELF, 1), &mut t, 100, 0), 0);
    assert_eq!(f.num_used(), 0);
    // A transport flood is a flood.
    let mut p = req(0x80, 0xB1);
    p.header = ROUTE_TYPE_TRANSPORT_FLOOD | (PAYLOAD_TYPE_REQ << PH_TYPE_SHIFT);
    assert_eq!(send(&mut f, &p, &mut t, 25, 0), 5);
}

#[test]
fn a_path_cut_short_is_exempt() {
    let mut f = ReqLimit::new();
    // A payload length beyond the buffer is exempt: refused nothing, tracked nothing.
    let mut p = anon_path(0x80, 4, &[1, 2, 3, 4], 63, 60);
    p.payload_len = 255;
    assert!(!f.take(&p, 0, SELF));
    assert_eq!(f.num_used(), 0);
    // An out-of-range hop count is still read through the 64-byte path array (the first hop
    // is there), so it is a tracked class and nothing panics; there is no shorter path to cut.
    let mut q = anon_path(0x80, 1, &[1], 63, 60);
    q.path_len = 0xFF;
    assert!(!f.take(&q, 0, SELF));
    assert_eq!(f.num_used(), 1);
}

#[test]
fn a_refund_gives_back_the_last_token_only() {
    let mut f = ReqLimit::new();
    let p = req(0x80, 0xB1);
    f.take(&p, 0, SELF);
    assert_eq!(f.last_tokens(), Some(19));
    f.refund();
    f.refund(); // twice is once
    assert_eq!(f.slot(0).tokens(), 20);
    // Never past the burst, and nothing after a refusal or an exempt packet.
    f.take(&p, 0, SELF);
    f.take(&req(SELF, 1), 0, SELF);
    f.refund();
    assert_eq!(f.slot(0).tokens(), 19, "the exempt packet cleared the mark");
    assert_eq!(send(&mut f, &p, &mut 0, 19, 0), 0);
    assert!(f.take(&p, 0, SELF));
    f.refund();
    assert_eq!(
        f.slot(0).tokens(),
        0,
        "a refused packet spent nothing to give back"
    );
}

#[test]
fn a_throttled_class_outlives_newcomers() {
    let mut f = ReqLimit::new();
    let hot = req(0x80, 0xB1);
    let mut t = 0;
    send(&mut f, &hot, &mut t, 25, 0);
    // 100 newcomers over the 31 free slots: each evicts a fuller one, never the throttled.
    for i in 0..100u8 {
        assert!(!f.take(&req(0x81, i), t, SELF));
    }
    assert_eq!(f.num_used(), SLOTS);
    assert!(f.take(&hot, t, SELF), "still throttled, not evicted");
    // Among equally full classes the first slot goes, whatever its age. The first newcomer
    // takes slot 0 and is then the youngest class; the second newcomer takes slot 0 again.
    let mut g = ReqLimit::new();
    for i in 0..SLOTS as u8 {
        g.take(&req(0x81, i), 0, SELF);
    }
    g.take(&req(0x82, 0), 25, SELF);
    assert_eq!(g.slot(0).id[1], 0x82);
    g.take(&req(0x83, 0), 26, SELF);
    assert_eq!(g.slot(0).id[1], 0x83, "the youngest was evicted, by index");
    assert!(
        (1..SLOTS).all(|i| g.slot(i).id[1] == 0x81),
        "no other was touched"
    );
    assert_eq!(g.num_used(), SLOTS);
}

#[test]
fn the_clock_wraps_without_a_hitch() {
    let mut f = ReqLimit::new();
    let p = req(0x80, 0xB1);
    // A burst that straddles the wrap is still a burst of 20.
    let mut t = 65_525;
    assert_eq!(send(&mut f, &p, &mut t, 25, 1), 5);
    assert_eq!(t, 14);
    // 30 s on (still across the wrap): one token.
    assert!(!f.take(&p, 20, SELF));
    assert!(f.take(&p, 20, SELF));
    // A class idle past the wrap for a full refill is forgotten, not taken for young.
    f.hourly(5_000);
    assert_eq!(f.num_used(), 0);
    // A poller every 100 s across the wrap is never refused.
    let mut t = 65_000;
    assert_eq!(send(&mut f, &req(0x80, 2), &mut t, 40, 100), 0);
}

#[test]
fn hourly_frees_the_idle_and_keeps_the_rest() {
    let mut f = ReqLimit::new();
    f.take(&req(0x80, 1), 0, SELF);
    f.take(&req(0x80, 2), 500, SELF);
    f.hourly(599);
    assert_eq!(f.num_used(), 2);
    f.hourly(600);
    assert_eq!(f.num_used(), 1, "idle for 600 s is gone");
    // After 18 h the 16-bit clock has gone round to young: the hourly call got there first.
    f.hourly(1100);
    assert_eq!(f.num_used(), 0);
}

#[test]
fn counters_clear_with_the_stats() {
    let mut f = ReqLimit::new();
    let mut t = 0;
    send(&mut f, &req(0x80, 1), &mut t, 22, 0);
    send(&mut f, &anon(0x80, 1), &mut t, 23, 0);
    assert_eq!((f.refused_req(), f.refused_anon()), (2, 3));
    f.clear_counters();
    assert_eq!((f.refused_req(), f.refused_anon()), (0, 0));
    assert_eq!(
        run(&mut f, "filter rate", t, true).1,
        "> on, keys 2/32, refused req:0 anon:0"
    );
    assert_eq!(f.num_used(), 2, "the table stays");
}

#[test]
fn status_on_off_and_the_errors() {
    let mut f = ReqLimit::new();
    let mut t = 0;
    assert_eq!(
        run(&mut f, "filter rate", 0, true),
        (Cmd::Done, "> on, keys 0/32, refused req:0 anon:0".into())
    );
    send(&mut f, &req(0x80, 1), &mut t, 32, 0);
    send(&mut f, &anon(0x80, 1), &mut t, 21, 0);
    let want = "> on, keys 2/32, refused req:12 anon:1";
    assert_eq!(run(&mut f, "filter rate status", t, true).1, want);
    assert_eq!(run(&mut f, "  filter   rate  status  ", t, true).1, want);
    // Refilled by the clock, not limited any more.
    assert_eq!(
        run(&mut f, "filter rate", t + 30, true).1,
        "> on, keys 2/32, refused req:12 anon:1"
    );
    assert_eq!(
        run(&mut f, "filter rate", t, false).1,
        "> off, keys 2/32, refused req:12 anon:1"
    );
    assert_eq!(
        run(&mut f, "filter rate on", t, false),
        (Cmd::On, "OK - rate limit on".into())
    );
    assert_eq!(f.num_used(), 2);
    assert_eq!(
        run(&mut f, "filter rate off", t, true),
        (Cmd::Off, "OK - rate limit off".into())
    );
    assert_eq!(f.num_used(), 0, "off empties the table");
    for bad in [
        "filter rate x",
        "filter rate on x",
        "filter rate topx",
        "filter rate top",
        "filter rate  ON",
    ] {
        assert_eq!(
            run(&mut f, bad, t, true),
            (Cmd::Done, "Err - filter rate [on|off|status]".into()),
            "{bad}"
        );
    }
}

#[test]
fn other_filter_lines_are_not_ours() {
    let mut f = ReqLimit::new();
    for line in [
        "filter",
        "filter dead",
        "filter top",
        "filter ratex",
        "filter rat",
        "filters",
        "filters rate",
        "filter-rate",
        "rate",
        "",
        "get filter rate",
    ] {
        assert_eq!(run(&mut f, line, 0, true).0, Cmd::NotOurs, "{line:?}");
    }
}

#[test]
fn fuzz_random_packets() {
    let mut f = ReqLimit::new();
    let mut s: u64 = 0x9e37_79b9_7f4a_7c15;
    let mut next = || {
        s ^= s << 13;
        s ^= s >> 7;
        s ^= s << 17;
        s
    };
    let mut now = 0u16;
    let (mut refused, mut passed) = (0u32, 0u32);
    for _ in 0..30_000 {
        let mut p = Packet::new();
        // Mostly requests, mostly floods, few hop shapes; the rest is anything.
        p.header = if next() % 8 == 0 {
            next() as u8
        } else {
            ROUTE_TYPE_FLOOD
                | ([PAYLOAD_TYPE_REQ, PAYLOAD_TYPE_ANON_REQ][(next() % 2) as usize]
                    << PH_TYPE_SHIFT)
        };
        p.path_len = if next() % 8 == 0 {
            next() as u8
        } else {
            [0, 1, 2, 0x41][(next() % 4) as usize]
        };
        p.payload_len = [0, 2, 51][(next() % 3) as usize];
        for b in p.path.iter_mut().chain(p.payload.iter_mut()) {
            *b = (next() % 2) as u8;
        }
        now = now.wrapping_add(u16::from(next() % 100 == 0) * (next() % 40) as u16);
        match next() % 5 {
            0 => f.hourly(now),
            1 => f.refund(),
            _ => {
                if f.take(&p, now, (next() % 3) as u8 + 1) {
                    refused += 1;
                    assert!(f.last_tokens().is_none());
                } else {
                    passed += 1;
                }
            }
        }
        assert!(f.num_used() <= SLOTS);
        for (i, a) in (0..SLOTS).map(|i| (i, f.slot(i))).filter(|(_, a)| a.used()) {
            assert!(a.tokens() <= BURST);
            assert!((i + 1..SLOTS).all(|j| {
                let b = f.slot(j);
                !b.used() || b.id != a.id
            }));
        }
    }
    assert!(
        refused > 100 && passed > 100,
        "{refused} {passed} used {} t {now}",
        f.num_used()
    );
    assert_eq!(f.refused_req() + f.refused_anon(), refused);
}
