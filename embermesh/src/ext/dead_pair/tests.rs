//! Port of ZephCore's `tests/unit/filter_tests.cpp` (UNIT-FILTER-001 to 012), plus cases for the
//! stored format and the bounds of every packet read.

use std::cell::RefCell;
use std::string::String as StdString;
use std::thread_local;
use std::vec::Vec;

use heapless::String;
use meshcore::consts::{
    PAYLOAD_TYPE_ACK, PAYLOAD_TYPE_ADVERT, PAYLOAD_TYPE_ANON_REQ, PAYLOAD_TYPE_GRP_TXT,
    PAYLOAD_TYPE_PATH, PAYLOAD_TYPE_REQ, PAYLOAD_TYPE_RESPONSE, PAYLOAD_TYPE_TXT_MSG,
    PH_TYPE_SHIFT, PUB_KEY_SIZE, ROUTE_TYPE_DIRECT, ROUTE_TYPE_FLOOD, ROUTE_TYPE_TRANSPORT_FLOOD,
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

fn req_on(dst: u8, src: u8, route: u8) -> Packet {
    mk(PAYLOAD_TYPE_REQ, route, &[dst, src], 20)
}

fn req(dst: u8, src: u8) -> Packet {
    req_on(dst, src, ROUTE_TYPE_FLOOD)
}

fn anon(dst: u8, key: u32) -> Packet {
    let k = key.to_be_bytes();
    mk(
        PAYLOAD_TYPE_ANON_REQ,
        ROUTE_TYPE_FLOOD,
        &[dst, k[0], k[1], k[2], k[3]],
        1 + PUB_KEY_SIZE + 2 + 16,
    )
}

fn reply(ty: u8, dst: u8, src: u8, route: u8) -> Packet {
    mk(ty, route, &[dst, src], 20)
}

/// Sends `n` requests `gap` minutes apart from `*t`; returns how many were refused.
fn burst(
    f: &mut DeadPairFilter,
    p: &Packet,
    t: &mut u16,
    n: usize,
    gap: u16,
    enforce: bool,
) -> usize {
    let mut refused = 0;
    for _ in 0..n {
        refused += usize::from(f.on_request(p, *t, enforce, SELF, true));
        *t = t.wrapping_add(gap);
    }
    refused
}

fn run(f: &mut DeadPairFilter, line: &str, now: u16, on: bool) -> (Cmd, StdString) {
    let mut out = String::<REPLY_CAP>::new();
    let c = f.command(line.as_bytes(), &mut out, REPLY_CAP, now, on, true);
    (c, out.as_str().into())
}

/// UNIT-FILTER-001.
#[test]
fn dead_after_eight_unanswered_over_two_hours_one_per_hour_passes() {
    let mut f = DeadPairFilter::new();
    let p = req(0x80, 0xB1);
    let mut t = 0;
    // 8 requests within an hour: many, but not old enough.
    assert_eq!(burst(&mut f, &p, &mut t, 8, 5, true), 0);
    assert_eq!(f.num_dead(), 0);
    // Still unanswered at 2 h: dead. The last forward was 85 min ago, so this one passes as the
    // hour's probe; the hold then counts from it.
    assert!(!f.on_request(&p, 120, true, SELF, true));
    assert_eq!(f.num_dead(), 1);
    assert!(f.urgent());
    assert_eq!(f.probes(), 1);
    assert!(f.on_request(&p, 150, true, SELF, true));
    assert!(f.on_request(&p, 179, true, SELF, true));
    assert!(!f.on_request(&p, 180, true, SELF, true));
    assert_eq!(f.probes(), 2);
    assert!(f.on_request(&p, 181, true, SELF, true));
    assert_eq!((f.refused_req(), f.refused_anon()), (3, 0));
    // Seven unanswered over many hours is not enough.
    let mut g = DeadPairFilter::new();
    let q = req(0x15, 0xB1);
    t = 0;
    assert_eq!(burst(&mut g, &q, &mut t, 7, 60, true), 0);
    assert_eq!(g.num_dead(), 0);
    // Off: the state still grows and the pair dies, nothing is refused.
    let mut h = DeadPairFilter::new();
    t = 0;
    assert_eq!(burst(&mut h, &p, &mut t, 20, 15, false), 0);
    assert_eq!(h.num_dead(), 1);
    assert_eq!((h.refused_req(), h.probes()), (0, 0));
    // Switched on later it uses what it gathered.
    assert!(h.on_request(&p, t, true, SELF, true));
}

/// UNIT-FILTER-002.
#[test]
fn any_reply_from_the_target_revives_the_pair() {
    let mut f = DeadPairFilter::new();
    let p = req(0x80, 0xB1);
    let mut t = 0;
    burst(&mut f, &p, &mut t, 10, 15, true);
    assert_eq!(f.num_dead(), 1);
    f.mark_saved();
    // Replies for other pairs change nothing.
    let other = reply(PAYLOAD_TYPE_RESPONSE, 0x80, 0xB1, ROUTE_TYPE_DIRECT); // wrong way round
    f.note_reply(&other, t);
    assert_eq!(f.num_dead(), 1);
    let ack = reply(PAYLOAD_TYPE_ACK, 0xB1, 0x80, ROUTE_TYPE_DIRECT);
    f.note_reply(&ack, t);
    assert_eq!(f.num_dead(), 1);
    // A direct RESPONSE, a flooded PATH or a TXT_MSG from 80 to B1 revives it.
    for ty in [
        PAYLOAD_TYPE_RESPONSE,
        PAYLOAD_TYPE_PATH,
        PAYLOAD_TYPE_TXT_MSG,
    ] {
        let route = if ty == PAYLOAD_TYPE_PATH {
            ROUTE_TYPE_FLOOD
        } else {
            ROUTE_TYPE_DIRECT
        };
        let r = reply(ty, 0xB1, 0x80, route);
        f.clear();
        burst(&mut f, &p, &mut t, 10, 15, true);
        assert_eq!(f.num_dead(), 1);
        f.mark_saved();
        f.note_reply(&r, t);
        assert_eq!(f.num_dead(), 0);
        assert!(f.urgent());
        assert!(!f.on_request(&p, t, true, SELF, true));
    }
    // ANON_REQ: keyed by 4 bytes of the sender key, revived by a reply to its first byte.
    let mut g = DeadPairFilter::new();
    let a1 = anon(0xAF, 0x3E2F_C4FF);
    let a2 = anon(0xAF, 0x3E00_0001);
    t = 0;
    burst(&mut g, &a1, &mut t, 10, 15, true);
    assert_eq!(g.num_dead(), 1);
    // Same first byte, other key: its own pair.
    assert!(!g.on_request(&a2, t, true, SELF, true));
    assert!(g.on_request(&a1, t, true, SELF, true));
    assert_eq!(g.refused_anon(), 3);
    let r = reply(PAYLOAD_TYPE_RESPONSE, 0x3E, 0xAF, ROUTE_TYPE_DIRECT);
    g.note_reply(&r, t);
    assert_eq!(g.num_dead(), 0);
}

/// UNIT-FILTER-003.
#[test]
fn only_flood_requests_to_others_are_tracked() {
    let mut f = DeadPairFilter::new();
    let mut t = 0;
    let mine = req(SELF, 0xB1);
    let direct = req_on(0x80, 0xB1, ROUTE_TYPE_DIRECT);
    let txt = reply(PAYLOAD_TYPE_TXT_MSG, 0x80, 0xB1, ROUTE_TYPE_FLOOD);
    let grp = mk(PAYLOAD_TYPE_GRP_TXT, ROUTE_TYPE_FLOOD, &[0x80, 0xB1], 20);
    let mut shortanon = anon(0x80, 1);
    shortanon.payload_len = PUB_KEY_SIZE as u8;
    let mut shortreq = req(0x80, 0xB1);
    shortreq.payload_len = 1;
    let advert = mk(PAYLOAD_TYPE_ADVERT, ROUTE_TYPE_FLOOD, &[0x80, 0xB1], 100);
    for p in [&mine, &direct, &txt, &grp, &shortanon, &shortreq, &advert] {
        let mut u = t;
        assert_eq!(burst(&mut f, p, &mut u, 20, 15, true), 0);
    }
    assert_eq!(f.num_used(), 0);
    assert!(f.last_slot().is_none());
    let tr = req_on(0x80, 0xB1, ROUTE_TYPE_TRANSPORT_FLOOD);
    burst(&mut f, &tr, &mut t, 1, 1, true);
    assert_eq!(f.num_used(), 1);
    assert_eq!(f.last_slot().map(|s| s.dst), Some(0x80));
}

/// A packet whose `payload_len` is larger than the buffer, or zero, is never indexed past it.
#[test]
fn payload_lengths_are_bounds_checked() {
    let mut f = DeadPairFilter::new();
    for len in [0usize, 1, 2, 32, 33, 34, 184, 255] {
        for ty in [
            PAYLOAD_TYPE_REQ,
            PAYLOAD_TYPE_ANON_REQ,
            PAYLOAD_TYPE_RESPONSE,
            PAYLOAD_TYPE_PATH,
            PAYLOAD_TYPE_TXT_MSG,
        ] {
            let p = mk(ty, ROUTE_TYPE_FLOOD, &[], 0);
            let mut p = p;
            p.payload_len = len as u8;
            f.on_request(&p, 1, true, SELF, true);
            f.note_reply(&p, 1);
            let _ = is_addressed_to(&p, SELF);
        }
    }
}

/// UNIT-FILTER-004.
#[test]
fn full_table_evicts_one_offs_before_busy_and_recently_dead_pairs() {
    let mut f = DeadPairFilter::new();
    let mut t = 0;
    let dead = req(0x80, 0xB1);
    burst(&mut f, &dead, &mut t, 10, 15, true); // dead, heard at t = 135
    let busy = req(0x67, 0x22);
    for _ in 0..20 {
        // answered every time
        f.on_request(&busy, t, true, SELF, true);
        let r = reply(PAYLOAD_TYPE_RESPONSE, 0x22, 0x67, ROUTE_TYPE_DIRECT);
        f.note_reply(&r, t);
    }
    for i in 0..400usize {
        // one-offs
        let p = req((i & 0xFF) as u8, (0x10 + (i >> 8)) as u8);
        f.on_request(&p, t + 1, true, SELF, true);
    }
    assert_eq!(f.num_used(), SLOTS);
    assert_eq!(f.num_dead(), 1);
    assert!((0..SLOTS).any(|i| f.slot(i).key[0] == 0x22 && f.slot(i).dst == 0x67));
    // Against busier live pairs, a dead pair keeps its slot only while it was heard within 6 h
    // (last heard at 135).
    for later in [135 + 6 * 60 - 1, 135 + 6 * 60] {
        let mut g = DeadPairFilter::new();
        t = 0;
        burst(&mut g, &dead, &mut t, 10, 15, true);
        for i in 0..SLOTS - 1 {
            let b = req(0x77, i as u8);
            let r = reply(PAYLOAD_TYPE_RESPONSE, i as u8, 0x77, ROUTE_TYPE_DIRECT);
            for _ in 0..30 {
                g.on_request(&b, later, true, SELF, true);
                g.note_reply(&r, later);
            }
        }
        assert_eq!(g.num_used(), SLOTS);
        let n = req(0x99, 0x98);
        g.on_request(&n, later, true, SELF, true);
        assert_eq!(g.num_dead(), usize::from(later < 135 + 6 * 60));
    }
}

/// UNIT-FILTER-005.
#[test]
fn hourly_halves_rates_forgets_old_pairs_and_the_clock_wraps() {
    let mut f = DeadPairFilter::new();
    let p = req(0x80, 0xB1);
    let mut t = 0xFF00u16; // across the 16-bit wrap
    burst(&mut f, &p, &mut t, 10, 15, true);
    assert_eq!(f.num_dead(), 1);
    let last = t.wrapping_sub(15);
    let rate = f.slot(0).rate;
    f.hourly(t);
    assert_eq!(f.slot(0).rate, rate / 2);
    assert_ne!(f.slot(0).flags & F_SPAN, 0);
    f.hourly(last.wrapping_add(TIMEOUT_MIN - 1));
    assert_eq!(f.num_used(), 1);
    f.mark_saved();
    f.hourly(last.wrapping_add(TIMEOUT_MIN));
    assert_eq!(f.num_used(), 0);
    assert_eq!(f.timed_out(), 1);
    assert!(f.dirty());
    assert!(f.urgent());
    // A reply keeps the pair alive past the timeout.
    let mut g = DeadPairFilter::new();
    t = 0;
    burst(&mut g, &p, &mut t, 1, 1, true);
    let r = reply(PAYLOAD_TYPE_PATH, 0xB1, 0x80, ROUTE_TYPE_DIRECT);
    g.note_reply(&r, 5000);
    g.hourly(TIMEOUT_MIN + 10);
    assert_eq!(g.num_used(), 1);
}

fn save(f: &DeadPairFilter, now: u16) -> Vec<u8> {
    f.save_to_vec::<BLOB_MAX>(now).to_vec()
}

/// UNIT-FILTER-006.
#[test]
fn save_and_load_keep_pairs_and_ages_anything_else_loads_empty() {
    let mut f = DeadPairFilter::new();
    let mut t = 100;
    let p = req(0x80, 0xB1);
    burst(&mut f, &p, &mut t, 10, 15, true);
    f.on_request(&p, t, true, SELF, true); // refused once
    let a = anon(0xAF, 0x3E2F_C4FF);
    burst(&mut f, &a, &mut t, 2, 5, true);
    let m = save(&f, t);
    assert_eq!(m.len(), HDR_SIZE + 2 * REC_SIZE);
    // Loaded after a reboot (clock at 3): same pairs, same ages.
    let mut g = DeadPairFilter::new();
    assert!(g.load_from_slice(&m, 3));
    assert_eq!((g.num_used(), g.num_dead()), (2, 1));
    assert!(!g.dirty());
    let (_, r1) = run(&mut f, "filter dead", t, true);
    let (_, r2) = run(&mut g, "filter dead", 3, true);
    assert_eq!(r1, r2);
    assert!(g.on_request(&p, 3, true, SELF, true)); // still inside the hold
    // The largest table fits the stated maximum.
    let mut full = DeadPairFilter::new();
    for i in 0..SLOTS {
        let q = req(1, i as u8);
        full.on_request(&q, 0, true, SELF, true);
    }
    assert_eq!(save(&full, 0).len(), BLOB_MAX);
    // Ages are kept across a reboot (time switched off does not count); pairs saved past the
    // timeout are dropped at load, and the file is due a rewrite.
    let old = save(&f, t.wrapping_add(TIMEOUT_MIN));
    let mut h = DeadPairFilter::new();
    assert!(h.load_from_slice(&old, 0));
    assert_eq!(h.num_used(), 0);
    assert!(h.dirty());
    // Not a v3 table: refused, and the table is empty.
    let mut extra = m.clone();
    extra.push(0);
    let bad: Vec<Vec<u8>> = std::vec![
        std::vec![],
        std::vec![b'F', 1, 0, 0, 0, 0], // the old blacklist format
        std::vec![b'F', 2, 0, 0],       // version 2: no answered mark
        std::vec![b'F', 4, 0, 0],       // a later version
        std::vec![b'F', 3, 1, 0],
        std::vec![b'X', 3, 0, 0],
        std::vec![b'F', 3, 0, 1],
        std::vec![b'F', 3, 200, 0],
        std::vec![b'F', 3, 0],
        m[..m.len() - 1].to_vec(),
        extra,
    ];
    for b in bad {
        let mut k = DeadPairFilter::new();
        let mut u = t;
        burst(&mut k, &p, &mut u, 1, 1, true);
        assert!(!k.load_from_slice(&b, 0), "{b:?}");
        assert_eq!(k.num_used(), 0);
    }
}

/// The byte layout of a stored pair, from ZephCore's `FwdFilter::save`.
#[test]
fn stored_layout_is_zephcores() {
    let mut f = DeadPairFilter::new();
    let a = anon(0xAF, 0x3E2F_C4FF);
    let mut t = 10;
    burst(&mut f, &a, &mut t, 3, 4, true); // t_streak 10, t_fwd 18, t_use 18, streak 3, rate 3
    let b = save(&f, 30);
    assert_eq!(
        b,
        [
            b'F',
            3,
            1,
            0, // header
            0x3E,
            0x2F,
            0xC4,
            0xFF,
            0xAF,                // key, dst
            (1 << 0) | (3 << 3), // ANON (bit 1 of flags is bit 0 here), streak 3
            3,                   // rate
            0,
            0, // refused
            20,
            0,
            12,
            0,
            12,
            0, // ages of t_streak, t_fwd, t_use
        ]
    );
}

/// UNIT-FILTER-007.
#[test]
fn commands_status_on_off_dead_top_clear() {
    let mut f = DeadPairFilter::new();
    assert_eq!(run(&mut f, "get filter", 0, true).0, Cmd::NotOurs);
    assert_eq!(run(&mut f, "filters", 0, true).0, Cmd::NotOurs);
    let (c, r) = run(&mut f, "filter", 0, true);
    assert_eq!(c, Cmd::Done);
    assert_eq!(
        r,
        "> on, pairs 0/128, dead 0, refused req:0 anon:0, probes 0, timed out 0, sweepers on 0, \
         refused 0"
    );
    let (c, r) = run(&mut f, "filter status", 0, false);
    assert_eq!(c, Cmd::Done);
    assert!(r.starts_with("> off,"));
    assert_eq!(
        run(&mut f, "filter on", 0, true),
        (Cmd::On, "OK - filter on".into())
    );
    assert_eq!(
        run(&mut f, "filter off ", 0, true),
        (Cmd::Off, "OK - filter off".into())
    );
    assert_eq!(
        run(&mut f, "filter dead", 0, true),
        (Cmd::Done, "> (none)".into())
    );
    assert_eq!(
        run(&mut f, "filter top", 0, true),
        (Cmd::Done, "> (none)".into())
    );
    assert_eq!(
        run(&mut f, "filter rpt add dead", 0, true),
        (
            Cmd::Done,
            "Err - filter [on|off|status|dead|top|clear|sweepers on|off]".into()
        )
    );

    let mut t = 0;
    let p = req(0x80, 0xB1);
    burst(&mut f, &p, &mut t, 10, 15, true);
    f.on_request(&p, t, true, SELF, true);
    let a = anon(0xAF, 0x3E2F_C4FF);
    let mut u = 0;
    burst(&mut f, &a, &mut u, 3, 1, true);
    assert_eq!(run(&mut f, "filter dead", t + 5, true).1, "> b1>80 r3 5m");
    assert_eq!(
        run(&mut f, "filter top", 0, true).1,
        "> b1>80 6/h dead 3e2fc4ff>af 2/h u3"
    );
    assert_eq!(
        run(&mut f, "filter", 0, true).1,
        "> on, pairs 2/128, dead 1, refused req:3 anon:0, probes 0, timed out 0, sweepers on 0, \
         refused 0"
    );

    // A long list stops at the reply size with '+' (one requester per pair: no sweeper).
    for i in 0..40u8 {
        let q = req(0x55, 0x60 + i);
        let mut v = 0;
        burst(&mut f, &q, &mut v, 10, 15, true);
    }
    let r = run(&mut f, "filter dead", t, true).1;
    assert!(r.len() < REPLY_CAP);
    assert!(r.ends_with('+'));

    assert_eq!(run(&mut f, "filter clear", 0, true).0, Cmd::Cleared);
    assert_eq!((f.num_used(), f.refused_req()), (0, 0));
    f.clear_counters();
    assert_eq!(f.probes(), 0);
}

/// The reply of a command after a request tag has less room: nothing is cut inside an item.
#[test]
fn lists_respect_a_smaller_capacity() {
    let mut f = DeadPairFilter::new();
    for i in 0..40u8 {
        let q = req(0x55, 0x60 + i);
        let mut v = 0;
        burst(&mut f, &q, &mut v, 10, 15, true);
    }
    let mut out = String::<REPLY_CAP>::new();
    let cap = REPLY_CAP - 3;
    f.command(b"filter dead", &mut out, cap, 200, true, true);
    assert!(out.len() < cap);
    assert!(out.ends_with('+'));
    assert!(!out.ends_with(" +") || out.len() >= 2);
}

/// The 255+ rate shows with a plus, and `top` ranks by rate.
#[test]
fn top_marks_a_saturated_rate() {
    let mut f = DeadPairFilter::new();
    let p = req(0x80, 0xB1);
    for _ in 0..300 {
        f.on_request(&p, 0, false, SELF, true);
    }
    assert_eq!(f.slot(0).rate, 255);
    assert_eq!(run(&mut f, "filter top", 0, true).1, "> b1>80 128+/h u31");
}

/// The age format of `filter dead`: minutes, hours, days.
#[test]
fn dead_list_ages() {
    let mut f = DeadPairFilter::new();
    let p = req(0x80, 0xB1);
    let mut t = 0;
    burst(&mut f, &p, &mut t, 10, 15, true);
    let heard = t - 15;
    for (add, text) in [
        (0u16, "0m"),
        (59, "59m"),
        (60, "1h"),
        (48 * 60 - 1, "47h"),
        (48 * 60, "2d"),
    ] {
        assert_eq!(
            run(&mut f, "filter dead", heard + add, true).1,
            std::format!("> b1>80 r2 {text}")
        );
    }
}

thread_local! {
    static EVENTS: RefCell<StdString> = const { RefCell::new(StdString::new()) };
}

fn record(ev: Event, s: &Slot, _now: u16) {
    EVENTS.with(|e| {
        e.borrow_mut()
            .push_str(&std::format!("{}:{}:{} ", ev.name(), PairFmt(s), s.streak));
    });
}

fn events() -> StdString {
    EVENTS.with(|e| core::mem::take(&mut *e.borrow_mut()))
}

/// UNIT-FILTER-008.
#[test]
fn event_hook_sees_deaths_probes_answers_revivals_evictions_and_timeouts() {
    let mut f = DeadPairFilter::new();
    events();
    f.set_event_hook(Some(record));
    let p = req(0x80, 0xB1);
    let mut t = 0;
    burst(&mut f, &p, &mut t, 8, 15, true); // t = 0..105, streak 8
    f.on_request(&p, 200, true, SELF, true); // dead, and the hour's probe
    let r = reply(PAYLOAD_TYPE_RESPONSE, 0xB1, 0x80, ROUTE_TYPE_DIRECT);
    f.note_reply(&r, 201); // revived
    f.on_request(&p, 202, true, SELF, true);
    f.on_request(&p, 203, true, SELF, true);
    f.note_reply(&r, 204); // answered after 2
    f.note_reply(&r, 205); // nothing outstanding: no event
    assert_eq!(
        events(),
        "dead:b1>80:8 probe:b1>80:8 alive:b1>80:9 answer:b1>80:2 "
    );
    for i in 0..SLOTS {
        let q = req(1, i as u8);
        f.on_request(&q, 206, true, SELF, true);
    }
    assert!(events().starts_with("evict:"));
    f.hourly(206 + TIMEOUT_MIN);
    assert!(events().starts_with("timeout:"));
    assert_eq!(f.num_used(), 0);
}

/// A reply revives every pair with the same requester and target bytes, REQ and ANON alike (a
/// one-byte hash collides; the error is on the cautious side).
#[test]
fn a_reply_revives_colliding_pairs() {
    let mut f = DeadPairFilter::new();
    let p = req(0xAF, 0x3E);
    let a = anon(0xAF, 0x3E00_0001);
    let mut t = 0;
    burst(&mut f, &p, &mut t, 10, 15, true);
    burst(&mut f, &a, &mut t, 10, 15, true);
    assert_eq!(f.num_dead(), 2);
    let r = reply(PAYLOAD_TYPE_RESPONSE, 0x3E, 0xAF, ROUTE_TYPE_DIRECT);
    f.note_reply(&r, t);
    assert_eq!(f.num_dead(), 0);
}

/// The span is latched, so a pair does not forget it spanned two hours when the clock wraps.
#[test]
fn span_survives_the_clock_wrap() {
    let mut f = DeadPairFilter::new();
    let p = req(0x80, 0xB1);
    let mut t = 0u16;
    burst(&mut f, &p, &mut t, 8, 1, true); // streak 8, started at 0
    f.hourly(130); // latches the span
    // The clock wraps and the streak start is seen as only 70 minutes old: the latch still counts.
    let later = 70;
    assert!(!f.on_request(&p, later, true, SELF, true));
    assert_eq!(f.num_dead(), 1);
}

/// UNIT-FILTER-012: forged requests cannot kill an answered pair for 7 days, across a restart.
#[test]
fn an_answered_pair_dies_only_after_seven_days_without_a_reply() {
    let mut f = DeadPairFilter::new();
    let p = req(0x80, 0xB1);
    let r = reply(PAYLOAD_TYPE_RESPONSE, 0xB1, 0x80, ROUTE_TYPE_DIRECT);
    assert!(!f.on_request(&p, 0, true, SELF, true));
    f.note_reply(&r, 1);
    // One request every 15 min and no reply: all pass, hourly ticks included.
    let mut t = 2u16;
    while t < 3000 {
        assert!(!f.on_request(&p, t, true, SELF, true));
        if t % 60 < 15 {
            f.hourly(t);
        }
        t += 15;
    }
    assert_eq!(f.num_dead(), 0);
    // The protection and its age survive a restart.
    let m = save(&f, t);
    let mut g = DeadPairFilter::new();
    assert!(g.load_from_slice(&m, 0));
    assert_eq!(g.slot(0).flags & (F_ANSWERED | F_SPAN), F_ANSWERED);
    // The streak's first request, on the new clock.
    let start = 0u16.wrapping_sub(t - 2);
    let mut u = 0u16;
    while u.wrapping_sub(start) < ANSWERED_SPAN_MIN {
        assert!(!g.on_request(&p, u, true, SELF, true), "{u}");
        u += 15;
    }
    assert_eq!(g.num_dead(), 0);
    // Seven days without a reply: dead like any other pair.
    assert!(g.on_request(&p, u, true, SELF, true));
    assert_eq!(g.num_dead(), 1);
    // A dead answered pair is still dead after a restart; a reply revives it for 7 days more.
    let d = save(&g, u);
    let mut h = DeadPairFilter::new();
    assert!(h.load_from_slice(&d, 0));
    assert_eq!(h.num_dead(), 1);
    assert!(h.on_request(&p, 1, true, SELF, true));
    h.note_reply(&r, 2);
    let mut v = 3;
    assert_eq!(burst(&mut h, &p, &mut v, 40, 15, true), 0);
    assert_eq!(h.num_dead(), 0);
    // Only the answered pair is protected: the same requester to another target dies after 2 h.
    let q = req(0x81, 0xB1);
    v = 700;
    assert!(burst(&mut h, &q, &mut v, 10, 15, true) > 0);
    assert_eq!(h.num_dead(), 1);
}

/// The answered mark is bit 2 of a stored record's flags, and a span that was only latched in
/// RAM is not stored.
#[test]
fn the_answered_mark_is_stored_and_the_span_latch_is_not() {
    let mut f = DeadPairFilter::new();
    let p = req(0x80, 0xB1);
    f.on_request(&p, 0, true, SELF, true);
    let r = reply(PAYLOAD_TYPE_RESPONSE, 0xB1, 0x80, ROUTE_TYPE_DIRECT);
    f.note_reply(&r, 1);
    assert_eq!(save(&f, 1)[HDR_SIZE + 5], 1 << 2);
    // Never answered: the span is latched in RAM, the file only has the age.
    let mut g = DeadPairFilter::new();
    g.on_request(&p, 0, true, SELF, true);
    g.hourly(130);
    assert_ne!(g.slot(0).flags & F_SPAN, 0);
    assert_eq!(save(&g, 130)[HDR_SIZE + 5], 1 << 3);
}

/// The 7 days of an answered pair are latched like the 2 hours, so they survive the clock wrap.
#[test]
fn an_answered_span_survives_the_clock_wrap() {
    let mut f = DeadPairFilter::new();
    let p = req(0x80, 0xB1);
    f.on_request(&p, 0, true, SELF, true);
    let r = reply(PAYLOAD_TYPE_RESPONSE, 0xB1, 0x80, ROUTE_TYPE_DIRECT);
    f.note_reply(&r, 1);
    let mut t = 2;
    burst(&mut f, &p, &mut t, 8, 1, true); // streak 8, started at 2
    f.hourly(2 + ANSWERED_SPAN_MIN - 1);
    assert_eq!(f.slot(0).flags & F_SPAN, 0);
    // Heard again so that the pair does not time out, then the tick that latches.
    f.on_request(&p, 2 + ANSWERED_SPAN_MIN - 1, false, SELF, true);
    f.hourly(2 + ANSWERED_SPAN_MIN);
    assert_ne!(f.slot(0).flags & F_SPAN, 0);
    assert_eq!(f.num_dead(), 0);
    f.on_request(&p, 70, true, SELF, true); // the streak start looks 68 minutes old
    assert_eq!(f.num_dead(), 1);
}

/// A live pair whose streak began more than 65,535 minutes ago: the restart must not make it look
/// young. Asked every 6.5 days, so it is never forgotten and has its eighth request after 45 days.
#[test]
fn a_latched_span_survives_a_restart_after_the_clock_wrap() {
    const GAP: u16 = 9_360;
    for answered in [false, true] {
        let mut f = DeadPairFilter::new();
        let p = req(0x80, 0xB1);
        let mut t = 0u16;
        if answered {
            f.on_request(&p, t, true, SELF, true);
            let r = reply(PAYLOAD_TYPE_RESPONSE, 0xB1, 0x80, ROUTE_TYPE_DIRECT);
            f.note_reply(&r, t);
        }
        burst(&mut f, &p, &mut t, 8, GAP, true);
        assert_eq!((f.slot(0).streak, f.num_dead()), (8, 0));
        assert_ne!(f.slot(0).flags & F_SPAN, 0);
        let span = if answered {
            ANSWERED_SPAN_MIN
        } else {
            SPAN_MIN
        };
        // The streak is 7 gaps old: 15 minutes before the wrap, and 5 and 105 minutes after it.
        for (since_last, true_age) in [(0, 65_520), (21, 5), (121, 105)] {
            let now = t.wrapping_sub(GAP).wrapping_add(since_last);
            assert_eq!(age(now, f.slot(0).t_streak), true_age);
            let mut g = DeadPairFilter::new();
            assert!(g.load_from_slice(&save(&f, now), 0));
            assert_eq!(age(0, g.slot(0).t_streak), span);
            g.hourly(60);
            // The next request finds the pair dead, as it does without the restart.
            g.on_request(&p, 70, true, SELF, true);
            assert_eq!(g.num_dead(), 1, "answered {answered}, age {true_age}");
        }
    }
}

/// Runs of less than an hour, each with a save, never latch the span: the stored age must not creep
/// past the wrap over them.
#[test]
fn short_runs_do_not_carry_a_streak_age_past_the_wrap() {
    for answered in [false, true] {
        let mut f = DeadPairFilter::new();
        let p = req(0x80, 0xB1);
        let mut t = 0u16;
        if answered {
            f.on_request(&p, t, true, SELF, true);
            let r = reply(PAYLOAD_TYPE_RESPONSE, 0xB1, 0x80, ROUTE_TYPE_DIRECT);
            f.note_reply(&r, t);
        }
        burst(&mut f, &p, &mut t, 7, 9_360, true);
        assert_eq!((f.slot(0).streak, f.num_dead()), (7, 0));
        // Fifteen minutes before an age that is stored as the span.
        let mut blob = save(&f, WRAP_NEAR_MIN - 15);
        for _ in 0..4 {
            let mut g = DeadPairFilter::new();
            assert!(g.load_from_slice(&blob, 0));
            assert_eq!(g.slot(0).flags & F_SPAN, 0);
            blob = save(&g, 50);
        }
        let mut g = DeadPairFilter::new();
        assert!(g.load_from_slice(&blob, 0));
        // The eighth unanswered request, then the one that finds the pair dead.
        g.on_request(&p, 1, true, SELF, true);
        g.on_request(&p, 2, true, SELF, true);
        assert_eq!(g.num_dead(), 1, "answered {answered}");
    }
}

/// Every other streak age is stored as it is.
#[test]
fn a_streak_age_the_clock_still_holds_is_stored_as_it_is() {
    let mut f = DeadPairFilter::new();
    let p = req(0x80, 0xB1);
    f.on_request(&p, 0, true, SELF, true);
    let stored = |f: &DeadPairFilter, now| {
        let b = save(f, now);
        u16::from_le_bytes([b[HDR_SIZE + 9], b[HDR_SIZE + 10]])
    };
    assert_eq!(stored(&f, 50), 50);
    f.hourly(130);
    assert_ne!(f.slot(0).flags & F_SPAN, 0);
    for now in [130, 5_000, WRAP_NEAR_MIN - 1] {
        assert_eq!(stored(&f, now), now);
    }
    assert_eq!(stored(&f, WRAP_NEAR_MIN), SPAN_MIN);
}

/// One request each to `n` targets from `first`, `gap` minutes apart from `*t`; returns how many
/// were refused.
fn sweep_targets(
    f: &mut DeadPairFilter,
    src: u8,
    first: u8,
    n: u8,
    t: &mut u16,
    gap: u16,
) -> usize {
    let mut refused = 0;
    for i in 0..n {
        let p = req(first + i, src);
        refused += usize::from(f.on_request(&p, *t, true, SELF, true));
        *t = t.wrapping_add(gap);
    }
    refused
}

/// UNIT-FILTER-009.
#[test]
fn a_sweeper_is_held_to_one_request_an_hour() {
    let mut f = DeadPairFilter::new();
    let mut t = 0;
    // 16 requests to 16 targets reach 150 min: the 17th, at 160, finds a sweeper.
    assert_eq!(sweep_targets(&mut f, 0xBF, 0x01, 16, &mut t, 10), 0);
    assert_eq!(f.num_sweepers(t), 1);
    // 160..190, last forward at 150.
    assert_eq!(sweep_targets(&mut f, 0xBF, 0x11, 4, &mut t, 10), 4);
    assert!(f.last_swept());
    assert_eq!(f.refused_sweep(), 4);
    assert_eq!((f.refused_req(), f.num_dead()), (0, 0)); // not the pair rule
    t = 210;
    assert_eq!(sweep_targets(&mut f, 0xBF, 0x30, 1, &mut t, 0), 0); // the hour's request
    assert!(!f.last_swept());
    assert_eq!(sweep_targets(&mut f, 0xBF, 0x31, 1, &mut t, 10), 1);
    // Another requester is not held.
    assert_eq!(sweep_targets(&mut f, 0x22, 0x31, 1, &mut t, 0), 0);
    // A message to the requester's byte from a node it never asked (another node with the same
    // hash talking) leaves it a sweeper.
    let chat = reply(PAYLOAD_TYPE_TXT_MSG, 0xBF, 0x38, ROUTE_TYPE_FLOOD);
    f.note_reply(&chat, t);
    assert_eq!(f.num_sweepers(t), 1);
    assert_eq!(sweep_targets(&mut f, 0xBF, 0x41, 1, &mut t, 1), 1);
    // A reply from a target it asked clears it; it must sweep again to be held.
    let r = reply(PAYLOAD_TYPE_RESPONSE, 0xBF, 0x05, ROUTE_TYPE_DIRECT);
    f.note_reply(&r, t);
    assert_eq!(f.num_sweepers(t), 0);
    assert_eq!(sweep_targets(&mut f, 0xBF, 0x40, 1, &mut t, 1), 0);

    // Too few targets is the pair rule's business, not a sweep.
    let mut g = DeadPairFilter::new();
    t = 0;
    for i in 0..30u8 {
        g.on_request(&req(0x80 + i % 3, 0xB1), t, true, SELF, true);
        t += 10;
    }
    assert_eq!((g.num_sweepers(t), g.refused_sweep()), (0, 0));

    // Off (the sweeper switch or the whole filter): tracked, nothing held by it.
    for (enforce, sweep) in [(true, false), (false, true)] {
        let mut h = DeadPairFilter::new();
        t = 0;
        for i in 0..30u8 {
            assert!(!h.on_request(&req(0x01 + i, 0xBF), t, enforce, SELF, sweep));
            t += 10;
        }
        assert_eq!(h.num_sweepers(t), 1);
    }
}

/// The edges of the sweeper rule: 16 requests, 8 targets and 2 hours are all needed, and targets
/// are told apart by the low 5 bits of the hash.
#[test]
fn the_sweeper_thresholds() {
    let swept = |requests: u8, targets: u8, step: u8, span: u16| {
        let mut f = DeadPairFilter::new();
        for i in 0..requests {
            let t = if i + 1 == requests { span } else { 0 };
            f.on_request(&req((i % targets) * step, 0xBF), t, true, SELF, true);
        }
        f.num_sweepers(span) == 1
    };
    assert!(swept(16, 8, 1, SPAN_MIN));
    assert!(!swept(15, 8, 1, SPAN_MIN));
    assert!(!swept(16, 7, 1, SPAN_MIN));
    assert!(!swept(16, 8, 1, SPAN_MIN - 1));
    // Hashes 32 apart share a bit.
    assert!(!swept(16, 8, 32, SPAN_MIN));
}

/// UNIT-FILTER-010.
#[test]
fn a_sweepers_answered_targets_pass_and_a_held_probe_is_not_counted() {
    let mut f = DeadPairFilter::new();
    let mut t = 0;
    let good = req(0x60, 0xBF);
    f.on_request(&good, t, true, SELF, true);
    let r = reply(PAYLOAD_TYPE_RESPONSE, 0xBF, 0x60, ROUTE_TYPE_DIRECT);
    t += 1;
    f.note_reply(&r, t);
    t = 10;
    sweep_targets(&mut f, 0xBF, 0x01, 20, &mut t, 10); // sweeper from 170
    assert_eq!(f.num_sweepers(t), 1);
    for _ in 0..5 {
        assert!(!f.on_request(&good, t, true, SELF, true));
        t += 1;
    }
    assert!(f.on_request(&req(0x61, 0xBF), t, true, SELF, true));

    // A dead pair of the sweeper: its hourly probe is due, but the requester's hold wins.
    let mut g = DeadPairFilter::new();
    t = 0;
    let dead = req(0x80, 0xBF);
    burst(&mut g, &dead, &mut t, 8, 15, true); // 0..105, streak 8
    sweep_targets(&mut g, 0xBF, 0x01, 10, &mut t, 5); // 120..165; held from 160, last forward 155
    assert_eq!(g.num_sweepers(t), 1);
    let held = g.refused_sweep();
    // The pair's hold is over, the requester's is not.
    let at = 105 + HOLD_MIN + 5;
    assert!(g.on_request(&dead, at, true, SELF, true));
    assert_eq!((g.num_dead(), g.probes(), g.refused_req()), (1, 0, 0));
    assert_eq!(g.refused_sweep(), held + 1);
}

/// UNIT-FILTER-011.
#[test]
fn sweepers_keep_their_slot_idle_requesters_go_after_a_day() {
    let mut f = DeadPairFilter::new();
    let mut t = 0;
    sweep_targets(&mut f, 0xBF, 0x01, 20, &mut t, 10);
    for i in 0..40u8 {
        // one-off requesters
        f.on_request(&req(0x01, 0x10 + i), t, true, SELF, true);
    }
    assert_eq!(f.num_sweepers(t), 1);
    let mut a = anon(0x20, 0x5FAA_2D0B);
    for i in 0..20u8 {
        a.payload[0] = 0x20 + i;
        f.on_request(&a, t, true, SELF, true);
        t += 10;
    }
    assert_eq!(f.num_sweepers(t), 2);
    // Sweepers lead the list; no pair is dead.
    let r = run(&mut f, "filter dead", t, true).1;
    assert!(r.starts_with("> bf>* u20 "), "{r}");
    assert!(r.ends_with(" 5faa2d0b>* u20 10m"), "{r}");
    let r = run(&mut f, "filter", t, true).1;
    assert!(r.contains(", sweepers on 2, refused "), "{r}");
    // Unheard for a day: forgotten at the hourly tick (bf last heard at 190, 5faa2d0b at 390).
    let day = 390 + RQ_IDLE_MIN - 1;
    f.hourly(day);
    assert_eq!(f.num_sweepers(day), 1);
    assert!(!run(&mut f, "filter dead", day, true).1.contains("bf>*"));
    f.hourly(day + 1);
    assert_eq!(f.num_sweepers(day + 1), 0);

    // filter clear forgets requesters too.
    let mut g = DeadPairFilter::new();
    t = 0;
    sweep_targets(&mut g, 0xBF, 0x01, 20, &mut t, 10);
    assert_eq!(run(&mut g, "filter clear", t, true).0, Cmd::Cleared);
    assert_eq!((g.num_sweepers(t), g.refused_sweep()), (0, 0));
    assert_eq!(sweep_targets(&mut g, 0xBF, 0x40, 1, &mut t, 1), 0);
    // The switch.
    assert_eq!(
        run(&mut g, "filter sweepers off", 0, true),
        (Cmd::SweepOff, "OK - sweepers off".into())
    );
    assert_eq!(
        run(&mut g, "filter  sweepers on ", 0, true),
        (Cmd::SweepOn, "OK - sweepers on".into())
    );
    assert_eq!(run(&mut g, "filter sweepers", 0, true).0, Cmd::Done);
    let mut out = String::<REPLY_CAP>::new();
    g.command(b"filter status", &mut out, REPLY_CAP, 0, true, false);
    assert!(out.ends_with(", sweepers off 0, refused 0"), "{out}");
}

/// Many sweepers make a `filter dead` longer than the reply: it ends in `+`, inside the room.
#[test]
fn a_long_sweeper_list_is_cut_with_a_plus() {
    let mut f = DeadPairFilter::new();
    for k in 0..RQ_SLOTS as u8 {
        let mut a = anon(0, u32::from_be_bytes([k, 1, 2, 3]));
        for i in 0..16u8 {
            a.payload[0] = i;
            f.on_request(&a, 0, false, SELF, true);
        }
    }
    let now = SPAN_MIN;
    assert_eq!(f.num_sweepers(now), RQ_SLOTS);
    let r = run(&mut f, "filter dead", now, true).1;
    assert!(r.len() < REPLY_CAP, "{r}");
    assert!(r.starts_with("> 00010203>* u16 2h "), "{r}");
    assert!(r.ends_with('+'), "{r}");
}

/// A dead pair's span is not stored: the load restores it, so the pair stays dead although its
/// stored streak looks younger than the span (the 16-bit ages wrap after 45 days).
#[test]
fn a_loaded_dead_pair_is_still_held() {
    // Stored flag bits: 1 is dead, 2 is answered.
    for answered in [0, 1 << 2] {
        let mut file = std::vec![BLOB_MAGIC, BLOB_VERSION, 1, 0];
        // key, dst, flags | streak 8, rate, refused, three ages of 10 minutes
        file.extend_from_slice(&[0xB1, 0, 0, 0, 0x80, (1 << 1) | answered | (8 << 3), 1]);
        file.extend_from_slice(&[0, 0, 10, 0, 10, 0, 10, 0]);
        let mut f = DeadPairFilter::new();
        assert!(f.load_from_slice(&file, 0));
        assert_eq!(f.num_dead(), 1);
        assert!(
            f.on_request(&req(0x80, 0xB1), 0, true, SELF, true),
            "answered bit {answered}"
        );
    }
}
