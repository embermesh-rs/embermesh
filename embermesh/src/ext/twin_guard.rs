//! The repeater's twin guard (ZephCore 1.19.1 `TwinGuard`, `get/set twin.guard`).
//!
//! The LoRa payload CRC protects the last two payload bytes weakly, so a frame damaged there
//! can pass as good. A changed payload has a new packet hash, so each damaged copy would be
//! flooded mesh-wide as a new packet; recipients drop it on the MAC check and the airtime is
//! lost. The guard recognises such a "twin" of a flood this node already forwarded and lets the
//! caller refuse it.
//!
//! A twin has the payload type and length of a payload forwarded in the last [`WINDOW_MS`], the
//! same CRC-32 over all but its last [`TAIL`] bytes, and differs from it in 1 to [`MAX_BITS`] bits
//! within those bytes. The forwarded version must have been received at least [`MIN_SUPPORT`]
//! times on paths without this node, so a node whose own first copy was damaged never refuses
//! the genuine packet. Encrypted payload types only (their 2-byte MAC and AES blocks make two
//! genuine packets never that close).
//!
//! A ring of [`SLOTS`] entries holds the newest forwards: a CRC-32 of the payload before its
//! tail, and the tail itself, so a slot does not hold a whole payload. Pure logic, no I/O. The
//! clock is a wrapping `u32` of milliseconds.

use meshcore::consts::{
    MAX_PACKET_PAYLOAD, PAYLOAD_TYPE_ANON_REQ, PAYLOAD_TYPE_GRP_DATA, PAYLOAD_TYPE_GRP_TXT,
    PAYLOAD_TYPE_PATH, PAYLOAD_TYPE_REQ, PAYLOAD_TYPE_RESPONSE, PAYLOAD_TYPE_TXT_MSG,
};
use meshcore::packet::Packet;

/// Forwards remembered.
pub const SLOTS: usize = 16;
/// How long a forward stays a reference, in milliseconds.
pub const WINDOW_MS: u32 = 60_000;
/// The most bits a twin may differ in.
pub const MAX_BITS: u32 = 24;
/// Receptions (the forward itself counts one) that make a forward a reference.
pub const MIN_SUPPORT: u8 = 2;
/// Bytes at the end of a payload that are compared bit by bit; the bytes before them must match
/// exactly (by CRC-32).
pub const TAIL: usize = 20;

/// One remembered forward. 32 bytes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Slot {
    t_ms: u32,
    /// CRC-32 of the payload before its tail.
    head_crc: u32,
    ty: u8,
    /// Payload length; 0 = empty.
    len: u8,
    support: u8,
    /// The payload's last `tail_len(len)` bytes.
    tail: [u8; TAIL],
}

impl Slot {
    const EMPTY: Self = Self {
        t_ms: 0,
        head_crc: 0,
        ty: 0,
        len: 0,
        support: 0,
        tail: [0; TAIL],
    };

    fn live(&self, now_ms: u32) -> bool {
        self.len != 0 && now_ms.wrapping_sub(self.t_ms) < WINDOW_MS
    }
}

/// The twin guard's table.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TwinGuard {
    slots: [Slot; SLOTS],
    next: u8,
}

impl Default for TwinGuard {
    fn default() -> Self {
        Self::new()
    }
}

fn tail_len(len: usize) -> usize {
    len.min(TAIL)
}

/// The payload split into the part before the tail and the tail.
fn split(p: &Packet) -> (&[u8], &[u8]) {
    let pl = &p.payload[..usize::from(p.payload_len)];
    pl.split_at(pl.len() - tail_len(pl.len()))
}

/// CRC-32 (IEEE 802.3, reflected, polynomial 0xEDB88320), bit by bit: no table in flash, and
/// at most 164 bytes per flood. Not inlined: one copy serves the three callers.
#[inline(never)]
fn crc32(data: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &b in data {
        crc ^= u32::from(b);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xEDB8_8320 & (crc & 1).wrapping_neg());
        }
    }
    !crc
}

impl TwinGuard {
    /// An empty table.
    pub const fn new() -> Self {
        Self {
            slots: [Slot::EMPTY; SLOTS],
            next: 0,
        }
    }

    /// Flood packets of the payload types the rule covers.
    pub fn applies_to(p: &Packet) -> bool {
        p.is_route_flood()
            && matches!(
                p.payload_type(),
                PAYLOAD_TYPE_REQ
                    | PAYLOAD_TYPE_RESPONSE
                    | PAYLOAD_TYPE_TXT_MSG
                    | PAYLOAD_TYPE_GRP_TXT
                    | PAYLOAD_TYPE_GRP_DATA
                    | PAYLOAD_TYPE_ANON_REQ
                    | PAYLOAD_TYPE_PATH
            )
            && p.payload_len > 0
            && usize::from(p.payload_len) <= MAX_PACKET_PAYLOAD
    }

    /// Every flood reception, duplicates included: an exact copy of a remembered payload adds
    /// support unless it came back through this node (`via_self`).
    pub fn note_reception(&mut self, p: &Packet, via_self: bool, now_ms: u32) {
        if via_self || !Self::applies_to(p) {
            return;
        }
        let (head, tail) = split(p);
        let mut crc = None;
        for s in &mut self.slots {
            if !s.live(now_ms)
                || s.ty != p.payload_type()
                || s.len != p.payload_len
                || s.tail[..tail.len()] != *tail
            {
                continue;
            }
            if s.head_crc == *crc.get_or_insert_with(|| crc32(head)) {
                s.support = s.support.saturating_add(1);
                return;
            }
        }
    }

    /// The bits by which `p` differs from a remembered forward it is a twin of, 0 when it is not
    /// a twin.
    pub fn twin_bits(&self, p: &Packet, now_ms: u32) -> u32 {
        if !Self::applies_to(p) {
            return 0;
        }
        let (head, tail) = split(p);
        let mut crc = None;
        for s in &self.slots {
            if !s.live(now_ms)
                || s.support < MIN_SUPPORT
                || s.ty != p.payload_type()
                || s.len != p.payload_len
                || s.head_crc != *crc.get_or_insert_with(|| crc32(head))
            {
                continue;
            }
            let mut bits = 0;
            for (a, b) in s.tail.iter().zip(tail) {
                bits += (a ^ b).count_ones();
                if bits > MAX_BITS {
                    break;
                }
            }
            if bits != 0 && bits <= MAX_BITS {
                return bits;
            }
        }
        0
    }

    /// `p` is being forwarded: remember its payload, over the oldest slot. A copy that already
    /// held this node's hash (`via_self`) starts with no support.
    pub fn note_forward(&mut self, p: &Packet, via_self: bool, now_ms: u32) {
        if !Self::applies_to(p) {
            return;
        }
        let (head, tail) = split(p);
        let s = &mut self.slots[usize::from(self.next)];
        s.t_ms = now_ms;
        s.head_crc = crc32(head);
        s.ty = p.payload_type();
        s.len = p.payload_len;
        s.support = u8::from(!via_self);
        s.tail[..tail.len()].copy_from_slice(tail);
        self.next = (self.next + 1) % SLOTS as u8;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use meshcore::consts::{
        PAYLOAD_TYPE_ACK, PAYLOAD_TYPE_ADVERT, PAYLOAD_TYPE_CONTROL, PAYLOAD_TYPE_MULTIPART,
        PAYLOAD_TYPE_RAW_CUSTOM, PAYLOAD_TYPE_TRACE, ROUTE_TYPE_DIRECT, ROUTE_TYPE_FLOOD,
    };

    /// A real pair from station logs (a TXT_MSG): the twin's last byte went 0x77 to 0x47, 2 bits.
    const ORIG: [u8; 20] = [
        0x71, 0x49, 0x68, 0x83, 0x8D, 0x84, 0x0E, 0x13, 0x71, 0x67, 0x90, 0xE4, 0x0C, 0x61, 0xEB,
        0x77, 0x32, 0xB9, 0xA3, 0x77,
    ];

    fn pkt_of(payload: &[u8], ty: u8, route: u8) -> Packet {
        let mut p = Packet {
            header: route | (ty << 2),
            ..Packet::default()
        };
        p.payload[..payload.len()].copy_from_slice(payload);
        p.payload_len = payload.len() as u8;
        p
    }
    fn pkt(payload: &[u8]) -> Packet {
        pkt_of(payload, PAYLOAD_TYPE_TXT_MSG, ROUTE_TYPE_FLOOD)
    }
    fn twin_of(payload: &[u8], flip_bits: usize, ty: u8) -> Packet {
        let mut p = pkt_of(payload, ty, ROUTE_TYPE_FLOOD);
        let len = payload.len();
        for i in 0..flip_bits {
            p.payload[len - 1 - i / 8] ^= 1 << (i % 8);
        }
        p
    }
    fn twin(payload: &[u8], flip_bits: usize) -> Packet {
        twin_of(payload, flip_bits, PAYLOAD_TYPE_TXT_MSG)
    }
    /// Forwarded once, then heard again from a neighbour: support 2.
    fn forward_heard_twice(g: &mut TwinGuard, a: &Packet, t: u32) {
        g.note_reception(a, false, t);
        g.note_forward(a, false, t);
        g.note_reception(a, false, t + 100);
    }
    /// A tiny deterministic generator for filler payloads.
    fn next_random(seed: &mut u32) -> u32 {
        *seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        *seed >> 16
    }

    #[test]
    fn crc32_check_value() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        assert_eq!(crc32(&[]), 0);
    }

    #[test]
    fn slot_is_32_bytes() {
        assert_eq!(core::mem::size_of::<Slot>(), 32);
    }

    #[test]
    fn real_pair_refused_once_heard_twice() {
        let mut g = TwinGuard::new();
        let a = pkt(&ORIG);
        let mut b = pkt(&ORIG);
        b.payload[19] = 0x47;
        g.note_reception(&a, false, 0);
        g.note_forward(&a, false, 0);
        // Heard once: could be our own damaged copy.
        assert_eq!(g.twin_bits(&b, 50), 0);
        g.note_reception(&a, false, 100);
        assert_eq!(g.twin_bits(&b, 200), 2);
    }

    #[test]
    fn echoes_add_no_support() {
        let mut g = TwinGuard::new();
        let a = pkt(&ORIG);
        g.note_forward(&a, false, 0);
        for i in 0..3 {
            g.note_reception(&a, true, 100 + i);
        }
        assert_eq!(g.twin_bits(&twin(&ORIG, 1), 500), 0);
        // Forwarded a copy that already held our hash.
        let mut h = TwinGuard::new();
        h.note_forward(&a, true, 0);
        h.note_reception(&a, false, 100);
        assert_eq!(h.twin_bits(&twin(&ORIG, 1), 200), 0);
        h.note_reception(&a, false, 150);
        assert_eq!(h.twin_bits(&twin(&ORIG, 1), 200), 1);
    }

    #[test]
    fn window_is_60_s_and_wraps() {
        let mut g = TwinGuard::new();
        let a = pkt(&ORIG);
        forward_heard_twice(&mut g, &a, 1000);
        assert_eq!(g.twin_bits(&twin(&ORIG, 1), 1000 + WINDOW_MS - 1), 1);
        assert_eq!(g.twin_bits(&twin(&ORIG, 1), 1000 + WINDOW_MS), 0);
        let mut w = TwinGuard::new();
        forward_heard_twice(&mut w, &a, 0xFFFF_FF00);
        assert_eq!(w.twin_bits(&twin(&ORIG, 1), 0x0000_0100), 1);
    }

    #[test]
    fn distance_is_1_to_24_bits() {
        let mut g = TwinGuard::new();
        let a = pkt(&ORIG);
        forward_heard_twice(&mut g, &a, 0);
        assert_eq!(g.twin_bits(&a, 200), 0);
        assert_eq!(g.twin_bits(&twin(&ORIG, 24), 200), 24);
        assert_eq!(g.twin_bits(&twin(&ORIG, 25), 200), 0);
        // Anywhere in the last TAIL bytes counts.
        let mut body = pkt(&ORIG);
        body.payload[4] ^= 0x11;
        body.payload[9] ^= 0x80;
        assert_eq!(g.twin_bits(&body, 200), 3);
    }

    #[test]
    fn scope_is_encrypted_floods_of_one_type_and_length() {
        let mut g = TwinGuard::new();
        let a = pkt(&ORIG);
        forward_heard_twice(&mut g, &a, 0);
        assert_eq!(g.twin_bits(&twin_of(&ORIG, 1, PAYLOAD_TYPE_REQ), 200), 0);
        assert_eq!(g.twin_bits(&twin(&ORIG[..19], 1), 200), 0);
        let direct = pkt_of(&ORIG, PAYLOAD_TYPE_TXT_MSG, ROUTE_TYPE_DIRECT);
        assert!(!TwinGuard::applies_to(&direct));
        let mut d = twin(&ORIG, 1);
        d.header = ROUTE_TYPE_DIRECT | (PAYLOAD_TYPE_TXT_MSG << 2);
        assert_eq!(g.twin_bits(&d, 200), 0);
        for t in [
            PAYLOAD_TYPE_REQ,
            PAYLOAD_TYPE_RESPONSE,
            PAYLOAD_TYPE_TXT_MSG,
            PAYLOAD_TYPE_GRP_TXT,
            PAYLOAD_TYPE_GRP_DATA,
            PAYLOAD_TYPE_ANON_REQ,
            PAYLOAD_TYPE_PATH,
        ] {
            assert!(TwinGuard::applies_to(&pkt_of(&ORIG, t, ROUTE_TYPE_FLOOD)));
        }
        for t in [
            PAYLOAD_TYPE_ACK,
            PAYLOAD_TYPE_ADVERT,
            PAYLOAD_TYPE_TRACE,
            PAYLOAD_TYPE_MULTIPART,
            PAYLOAD_TYPE_CONTROL,
            PAYLOAD_TYPE_RAW_CUSTOM,
        ] {
            let o = pkt_of(&ORIG, t, ROUTE_TYPE_FLOOD);
            assert!(!TwinGuard::applies_to(&o));
            let mut h = TwinGuard::new();
            forward_heard_twice(&mut h, &o, 0);
            assert_eq!(h.twin_bits(&twin_of(&ORIG, 1, t), 200), 0);
        }
    }

    #[test]
    fn empty_and_oversized_payloads_are_out_of_scope() {
        let mut p = pkt(&ORIG);
        p.payload_len = 0;
        assert!(!TwinGuard::applies_to(&p));
        p.payload_len = (MAX_PACKET_PAYLOAD + 1) as u8;
        assert!(!TwinGuard::applies_to(&p));
        let mut g = TwinGuard::new();
        g.note_forward(&p, false, 0);
        g.note_reception(&p, false, 0);
        assert_eq!(g, TwinGuard::new());
        p.payload_len = MAX_PACKET_PAYLOAD as u8;
        assert!(TwinGuard::applies_to(&p));
    }

    #[test]
    fn ring_keeps_the_newest_slots() {
        let mut g = TwinGuard::new();
        let a = pkt(&ORIG);
        forward_heard_twice(&mut g, &a, 0);
        let mut seed = 7;
        for i in 0..SLOTS - 1 {
            let mut other = [0u8; 20];
            for b in &mut other {
                *b = next_random(&mut seed) as u8;
            }
            g.note_forward(&pkt(&other), false, 10 + i as u32);
        }
        assert_eq!(g.twin_bits(&twin(&ORIG, 1), 500), 1);
        let last = pkt_of(&ORIG, PAYLOAD_TYPE_GRP_TXT, ROUTE_TYPE_FLOOD);
        g.note_forward(&last, false, 400);
        assert_eq!(g.twin_bits(&twin(&ORIG, 1), 500), 0);
    }

    #[test]
    fn genuine_retries_are_far_apart() {
        let mut seed = 12345;
        let mut nearest = 1000;
        for _ in 0..2000 {
            let mut first = [0u8; 20];
            let mut retry = [0u8; 20];
            // Same destination and source.
            first[..2].copy_from_slice(&[0x9C, 0x42]);
            retry[..2].copy_from_slice(&[0x9C, 0x42]);
            for i in 2..20 {
                first[i] = next_random(&mut seed) as u8;
                retry[i] = next_random(&mut seed) as u8;
            }
            let bits: u32 = first
                .iter()
                .zip(&retry)
                .map(|(a, b)| (a ^ b).count_ones())
                .sum();
            nearest = nearest.min(bits);
            let mut g = TwinGuard::new();
            forward_heard_twice(&mut g, &pkt(&first), 0);
            let want = if bits <= MAX_BITS { bits } else { 0 };
            assert_eq!(g.twin_bits(&pkt(&retry), 200), want);
        }
        assert!(nearest > MAX_BITS);
    }

    #[test]
    fn only_the_tail_is_compared() {
        let mut lng = [0u8; 60];
        for (i, b) in lng.iter_mut().enumerate() {
            *b = ORIG[i % 20] ^ i as u8;
        }
        let mut g = TwinGuard::new();
        let a = pkt(&lng);
        forward_heard_twice(&mut g, &a, 0);
        // First tail byte.
        let mut edge = pkt(&lng);
        edge.payload[60 - TAIL] ^= 0x01;
        assert_eq!(g.twin_bits(&edge, 200), 1);
        // Last byte before the tail.
        let mut head = pkt(&lng);
        head.payload[59 - TAIL] ^= 0x01;
        assert_eq!(g.twin_bits(&head, 200), 0);
        // A tail twin with a changed head.
        let mut both = twin(&lng, 1);
        both.payload[0] ^= 0x80;
        assert_eq!(g.twin_bits(&both, 200), 0);
        // A changed head adds no support.
        let mut h = TwinGuard::new();
        let mut hc = pkt(&lng);
        hc.payload[3] ^= 0x04;
        h.note_reception(&a, false, 0);
        h.note_forward(&a, false, 0);
        h.note_reception(&hc, false, 50);
        assert_eq!(h.twin_bits(&twin(&lng, 1), 200), 0);
        h.note_reception(&a, false, 100);
        assert_eq!(h.twin_bits(&twin(&lng, 1), 200), 1);
        // A payload of TAIL bytes or less is compared whole.
        let mut s = TwinGuard::new();
        forward_heard_twice(&mut s, &pkt(&lng[..TAIL]), 0);
        let mut first = pkt(&lng[..TAIL]);
        first.payload[0] ^= 0x03;
        assert_eq!(s.twin_bits(&first, 200), 2);
        // Shorter than TAIL.
        let mut t = TwinGuard::new();
        forward_heard_twice(&mut t, &pkt(&lng[..5]), 0);
        assert_eq!(t.twin_bits(&twin(&lng[..5], 3), 200), 3);
    }

    #[test]
    fn support_saturates() {
        let mut g = TwinGuard::new();
        let a = pkt(&ORIG);
        g.note_forward(&a, false, 0);
        for _ in 0..300 {
            g.note_reception(&a, false, 10);
        }
        assert_eq!(g.slots[0].support, 255);
    }
}
