//! The repeater flood spam filter: a small table of recent flood sources that holds back
//! repeated adverts (a minimum gap and a timestamp replay check) and floods that exceed a
//! per-minute rate. The wiring into the repeater handler is separate.
//!
//! Everything read from a packet is untrusted radio input: every payload byte is read through
//! a bounds check against `payload_len`, and a payload too short for its class key is exempt
//! (forwarded, never booked), exactly as an unknown type is.
//!
//! Time is a wrapping millisecond counter; every comparison uses `wrapping_sub`.

use meshcore::consts::{
    PAYLOAD_TYPE_ADVERT, PAYLOAD_TYPE_ANON_REQ, PAYLOAD_TYPE_GRP_DATA, PAYLOAD_TYPE_GRP_TXT,
    PAYLOAD_TYPE_PATH, PAYLOAD_TYPE_REQ, PAYLOAD_TYPE_RESPONSE, PAYLOAD_TYPE_TXT_MSG,
};
use meshcore::packet::Packet;

/// Number of tracked sources.
pub const FILTER_SLOTS: usize = 32;
/// The fixed rate window.
pub const RATE_WINDOW_MS: u32 = 60_000;

/// Offset of the advert timestamp (after the 32-byte public key).
const ADVERT_TS_OFF: usize = 32;
/// Shortest advert payload that carries a timestamp.
const ADVERT_MIN_LEN: usize = ADVERT_TS_OFF + 4;
/// Set in the key of an advert slot, so eviction knows which expiry applies.
const KEY_ADVERT: u32 = 1;
/// Always set, so no key is 0 (the empty slot marker).
const KEY_USED: u32 = 2;

/// Counts of floods the repeater did not forward.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FloodDropStats {
    /// Dropped for the hop limit.
    pub hops: u32,
    /// Dropped by loop detection.
    pub loops: u32,
    /// Dropped by the advert gap or replay rule.
    pub advert: u32,
    /// Dropped by the rate rule.
    pub rate: u32,
}

/// What [`FloodFilter::check`] decided.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// Forward the packet.
    Forward,
    /// Drop: advert too soon, or its timestamp is not newer.
    AdvertGap,
    /// Drop: the source is over its rate.
    Rate,
}

#[derive(Clone, Copy, Debug, Default)]
struct Slot {
    /// FNV-1a of the class and key bytes, with the two flag bits; 0 is empty.
    key: u32,
    /// Advert: last forwarded time. Other: window start.
    start_ms: u32,
    /// Advert: last forwarded advert timestamp. Other: packets in the window.
    aux: u32,
}

/// The flood spam filter. See the module documentation.
#[derive(Clone, Debug)]
pub struct FloodFilter {
    slots: [Slot; FILTER_SLOTS],
    stats: FloodDropStats,
}

impl Default for FloodFilter {
    fn default() -> Self {
        Self::new()
    }
}

/// The class byte and key bytes of a packet, `None` when exempt or too short.
fn key_of(p: &Packet) -> Option<u32> {
    let len = usize::from(p.payload_len).min(p.payload.len());
    let pl = p.payload.get(..len)?;
    let (class, bytes, advert) = match p.payload_type() {
        PAYLOAD_TYPE_ADVERT => {
            if len < ADVERT_MIN_LEN {
                return None;
            }
            (b'A', pl.get(0..4)?, true)
        }
        PAYLOAD_TYPE_ANON_REQ => (b'N', pl.get(1..5)?, false),
        PAYLOAD_TYPE_REQ | PAYLOAD_TYPE_RESPONSE | PAYLOAD_TYPE_TXT_MSG | PAYLOAD_TYPE_PATH => {
            (b'D', pl.get(0..2)?, false)
        }
        PAYLOAD_TYPE_GRP_TXT | PAYLOAD_TYPE_GRP_DATA => (b'G', pl.get(0..1)?, false),
        _ => return None,
    };
    let mut h: u32 = 0x811c_9dc5;
    for &b in core::iter::once(&class).chain(bytes) {
        h = (h ^ u32::from(b)).wrapping_mul(0x0100_0193);
    }
    Some((h & !(KEY_ADVERT | KEY_USED)) | KEY_USED | if advert { KEY_ADVERT } else { 0 })
}

impl FloodFilter {
    /// An empty filter.
    pub const fn new() -> Self {
        Self {
            slots: [Slot {
                key: 0,
                start_ms: 0,
                aux: 0,
            }; FILTER_SLOTS],
            stats: FloodDropStats {
                hops: 0,
                loops: 0,
                advert: 0,
                rate: 0,
            },
        }
    }

    /// Decide on a flood packet; call it last. Returns [`Verdict::Forward`] without touching
    /// the table when `advert_gap_min` and `rate_per_min` are both 0. Books the packet only
    /// on `Forward`.
    pub fn check(
        &mut self,
        p: &Packet,
        now_ms: u32,
        advert_gap_min: u16,
        rate_per_min: u8,
    ) -> Verdict {
        if advert_gap_min == 0 && rate_per_min == 0 {
            return Verdict::Forward;
        }
        let is_advert = p.payload_type() == PAYLOAD_TYPE_ADVERT;
        if is_advert && advert_gap_min == 0 || !is_advert && rate_per_min == 0 {
            return Verdict::Forward;
        }
        let Some(key) = key_of(p) else {
            return Verdict::Forward;
        };
        let gap_ms = u32::from(advert_gap_min).saturating_mul(60_000);
        let idx = match self.slots.iter().position(|s| s.key == key) {
            Some(i) => i,
            None => {
                // A new source is always forwarded (no gap, replay or rate history).
                let i = self.victim(now_ms, gap_ms);
                self.slots[i] = Slot {
                    key,
                    start_ms: now_ms,
                    aux: if is_advert { advert_ts(p) } else { 1 },
                };
                return Verdict::Forward;
            }
        };
        let slot = &mut self.slots[idx];
        let elapsed = now_ms.wrapping_sub(slot.start_ms);
        if is_advert {
            let ts = advert_ts(p);
            let share = p.has_transport_codes() && p.transport_codes == [0, 0];
            if (!share && ts <= slot.aux) || elapsed < gap_ms {
                self.stats.advert = self.stats.advert.saturating_add(1);
                return Verdict::AdvertGap;
            }
            slot.start_ms = now_ms;
            slot.aux = slot.aux.max(ts);
        } else {
            if elapsed >= RATE_WINDOW_MS {
                slot.start_ms = now_ms;
                slot.aux = 0;
            }
            if slot.aux >= u32::from(rate_per_min) {
                self.stats.rate = self.stats.rate.saturating_add(1);
                return Verdict::Rate;
            }
            slot.aux += 1;
        }
        Verdict::Forward
    }

    /// The slot to reuse: an empty one, else an expired one, else the oldest start.
    fn victim(&self, now_ms: u32, gap_ms: u32) -> usize {
        if let Some(i) = self.slots.iter().position(|s| s.key == 0) {
            return i;
        }
        let age = |s: &Slot| now_ms.wrapping_sub(s.start_ms);
        let expired = |s: &Slot| {
            let limit = if s.key & KEY_ADVERT != 0 {
                gap_ms
            } else {
                RATE_WINDOW_MS
            };
            age(s) >= limit
        };
        if let Some(i) = self.slots.iter().position(expired) {
            return i;
        }
        self.slots
            .iter()
            .enumerate()
            .max_by_key(|(_, s)| age(s))
            .map_or(0, |(i, _)| i)
    }

    /// Count a flood dropped for the hop limit.
    pub fn note_hops(&mut self) {
        self.stats.hops = self.stats.hops.saturating_add(1);
    }

    /// Count a flood dropped by loop detection.
    pub fn note_loop(&mut self) {
        self.stats.loops = self.stats.loops.saturating_add(1);
    }

    /// The drop counters.
    pub fn stats(&self) -> FloodDropStats {
        self.stats
    }

    /// Zero the drop counters (the table is kept).
    pub fn reset_stats(&mut self) {
        self.stats = FloodDropStats::default();
    }
}

/// The advert timestamp; the caller has checked `payload_len >= ADVERT_MIN_LEN`.
fn advert_ts(p: &Packet) -> u32 {
    p.payload
        .get(ADVERT_TS_OFF..ADVERT_MIN_LEN)
        .and_then(|b| <[u8; 4]>::try_from(b).ok())
        .map_or(0, u32::from_le_bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use meshcore::consts::{ROUTE_TYPE_FLOOD, ROUTE_TYPE_TRANSPORT_FLOOD};

    fn pkt(ty: u8, payload: &[u8]) -> Packet {
        let mut p = Packet::new();
        p.header = ROUTE_TYPE_FLOOD | (ty << 2);
        p.payload[..payload.len()].copy_from_slice(payload);
        p.payload_len = payload.len() as u8;
        p
    }

    fn advert(prefix: u8, ts: u32) -> Packet {
        let mut pl = [0u8; 40];
        pl[..4].fill(prefix);
        pl[32..36].copy_from_slice(&ts.to_le_bytes());
        pkt(PAYLOAD_TYPE_ADVERT, &pl)
    }

    fn used(f: &FloodFilter) -> usize {
        f.slots.iter().filter(|s| s.key != 0).count()
    }

    #[test]
    fn off_path_touches_nothing() {
        let mut f = FloodFilter::new();
        for t in 0..100 {
            assert_eq!(f.check(&advert(1, t), t, 0, 0), Verdict::Forward);
            assert_eq!(f.check(&pkt(5, &[7]), t, 0, 0), Verdict::Forward);
        }
        assert_eq!(used(&f), 0);
        // A rule that does not apply to the class also leaves the table alone.
        assert_eq!(f.check(&pkt(5, &[7]), 0, 5, 0), Verdict::Forward);
        assert_eq!(f.check(&advert(1, 9), 0, 0, 5), Verdict::Forward);
        assert_eq!(used(&f), 0);
        assert_eq!(f.stats(), FloodDropStats::default());
    }

    #[test]
    fn key_classes() {
        let k = |p: &Packet| key_of(p).unwrap();
        // Direct class: only the first two bytes count.
        assert_eq!(
            k(&pkt(PAYLOAD_TYPE_TXT_MSG, &[1, 2, 3])),
            k(&pkt(PAYLOAD_TYPE_REQ, &[1, 2, 9, 9]))
        );
        assert_ne!(
            k(&pkt(PAYLOAD_TYPE_TXT_MSG, &[1, 2])),
            k(&pkt(PAYLOAD_TYPE_TXT_MSG, &[1, 3]))
        );
        // Group: channel hash only; class byte separates it from the others.
        assert_eq!(
            k(&pkt(PAYLOAD_TYPE_GRP_TXT, &[4, 1])),
            k(&pkt(PAYLOAD_TYPE_GRP_DATA, &[4, 2]))
        );
        assert_ne!(
            k(&pkt(PAYLOAD_TYPE_GRP_TXT, &[4])),
            k(&pkt(PAYLOAD_TYPE_ANON_REQ, &[0, 4, 0, 0, 0]))
        );
        // Anon: bytes 1..5, byte 0 ignored.
        assert_eq!(
            k(&pkt(PAYLOAD_TYPE_ANON_REQ, &[0, 1, 2, 3, 4, 5])),
            k(&pkt(PAYLOAD_TYPE_ANON_REQ, &[9, 1, 2, 3, 4])),
        );
        // Advert: first four bytes.
        assert_eq!(k(&advert(3, 1)), k(&advert(3, 2)));
        assert_ne!(k(&advert(3, 1)), k(&advert(4, 1)));
        // ACK and others are exempt.
        assert!(key_of(&pkt(3, &[1, 2, 3, 4, 5])).is_none());
        assert!(key_of(&pkt(9, &[1, 2, 3, 4, 5])).is_none());
        let mut f = FloodFilter::new();
        for _ in 0..5 {
            assert_eq!(f.check(&pkt(3, &[1, 2, 3]), 0, 1, 1), Verdict::Forward);
        }
        assert_eq!(used(&f), 0);
    }

    #[test]
    fn advert_gap_and_replay() {
        let mut f = FloodFilter::new();
        let gap = 10 * 60_000;
        assert_eq!(f.check(&advert(1, 100), 0, 10, 0), Verdict::Forward);
        // Too soon.
        assert_eq!(f.check(&advert(1, 200), gap - 1, 10, 0), Verdict::AdvertGap);
        // Old timestamp after the gap: replay.
        assert_eq!(f.check(&advert(1, 100), gap, 10, 0), Verdict::AdvertGap);
        assert_eq!(f.check(&advert(1, 50), gap, 10, 0), Verdict::AdvertGap);
        // Newer timestamp after the gap forwards and restarts the gap.
        assert_eq!(f.check(&advert(1, 101), gap, 10, 0), Verdict::Forward);
        assert_eq!(f.check(&advert(1, 300), gap + 1, 10, 0), Verdict::AdvertGap);
        // Another source is independent.
        assert_eq!(f.check(&advert(2, 1), gap + 1, 10, 0), Verdict::Forward);
        assert_eq!(f.stats().advert, 4);
        assert_eq!(f.stats().rate, 0);
    }

    #[test]
    fn share_advert_skips_replay_only() {
        let mut f = FloodFilter::new();
        let gap = 60_000;
        assert_eq!(f.check(&advert(1, 500), 0, 1, 0), Verdict::Forward);
        let mut s = advert(1, 500);
        s.header = ROUTE_TYPE_TRANSPORT_FLOOD | (PAYLOAD_TYPE_ADVERT << 2);
        assert!(s.has_transport_codes());
        s.transport_codes = [0, 0];
        // Same timestamp is fine for a share, but the gap still applies.
        assert_eq!(f.check(&s, gap - 1, 1, 0), Verdict::AdvertGap);
        assert_eq!(f.check(&s, gap, 1, 0), Verdict::Forward);
        // Non-zero transport codes are not a share.
        s.transport_codes = [1, 0];
        assert_eq!(f.check(&s, 2 * gap, 1, 0), Verdict::AdvertGap);
    }

    #[test]
    fn rate_window_rollover() {
        let mut f = FloodFilter::new();
        let p = pkt(PAYLOAD_TYPE_GRP_TXT, &[9, 0, 0]);
        for i in 0..3 {
            assert_eq!(f.check(&p, i * 1000, 0, 3), Verdict::Forward);
        }
        assert_eq!(f.check(&p, 5000, 0, 3), Verdict::Rate);
        assert_eq!(f.check(&p, RATE_WINDOW_MS - 1, 0, 3), Verdict::Rate);
        assert_eq!(f.stats().rate, 2);
        // The window is fixed from its start (time 0).
        for _ in 0..3 {
            assert_eq!(f.check(&p, RATE_WINDOW_MS, 0, 3), Verdict::Forward);
        }
        assert_eq!(f.check(&p, RATE_WINDOW_MS, 0, 3), Verdict::Rate);
        // Another key is separate.
        assert_eq!(f.check(&pkt(5, &[10]), 0, 0, 1), Verdict::Forward);
    }

    #[test]
    fn rate_window_wraps() {
        let mut f = FloodFilter::new();
        let p = pkt(PAYLOAD_TYPE_TXT_MSG, &[1, 2]);
        let t0 = u32::MAX - 10_000;
        assert_eq!(f.check(&p, t0, 0, 1), Verdict::Forward);
        assert_eq!(f.check(&p, t0.wrapping_add(20_000), 0, 1), Verdict::Rate);
        assert_eq!(
            f.check(&p, t0.wrapping_add(RATE_WINDOW_MS), 0, 1),
            Verdict::Forward
        );
    }

    #[test]
    fn eviction_order() {
        let mut f = FloodFilter::new();
        // Fill with rate slots started at t = 1000 + i.
        for i in 0..FILTER_SLOTS as u8 {
            let t = 1000 + u32::from(i);
            assert_eq!(f.check(&pkt(5, &[i]), t, 0, 1), Verdict::Forward);
        }
        assert_eq!(used(&f), FILTER_SLOTS);
        // None expired: the oldest (channel 0) is evicted.
        assert_eq!(f.check(&pkt(5, &[200]), 2000, 0, 1), Verdict::Forward);
        assert_eq!(f.check(&pkt(5, &[200]), 2000, 0, 1), Verdict::Rate);
        // Channel 0 was forgotten and starts afresh; this evicts channel 1.
        assert_eq!(f.check(&pkt(5, &[0]), 2001, 0, 1), Verdict::Forward);
        assert_eq!(f.check(&pkt(5, &[2]), 2002, 0, 1), Verdict::Rate);
        // Once the window passes, a new source reuses an expired slot, not the oldest.
        let late = 1000 + RATE_WINDOW_MS + 5;
        assert_eq!(f.check(&pkt(5, &[201]), late, 0, 1), Verdict::Forward);
        assert_eq!(f.check(&pkt(5, &[201]), late, 0, 1), Verdict::Rate);
    }

    #[test]
    fn advert_slot_outlives_rate_window() {
        let mut f = FloodFilter::new();
        let gap = 60 * 60_000;
        assert_eq!(f.check(&advert(1, 10), 0, 60, 1), Verdict::Forward);
        for i in 0..(FILTER_SLOTS as u8 - 1) {
            assert_eq!(f.check(&pkt(5, &[i]), 0, 60, 1), Verdict::Forward);
        }
        // Full; all rate slots expire after 60 s, the advert slot does not.
        assert_eq!(f.check(&pkt(5, &[100]), 61_000, 60, 1), Verdict::Forward);
        assert_eq!(f.check(&advert(1, 11), 61_000, 60, 1), Verdict::AdvertGap);
        assert_eq!(f.check(&advert(1, 11), gap, 60, 1), Verdict::Forward);
    }

    #[test]
    fn counters() {
        let mut f = FloodFilter::new();
        f.note_hops();
        f.note_loop();
        f.note_loop();
        assert_eq!(
            f.stats(),
            FloodDropStats {
                hops: 1,
                loops: 2,
                advert: 0,
                rate: 0
            }
        );
        f.reset_stats();
        assert_eq!(f.stats(), FloodDropStats::default());
    }

    #[test]
    fn short_payloads_are_exempt() {
        let mut f = FloodFilter::new();
        for (ty, len) in [(4u8, 35usize), (4, 3), (7, 4), (2, 1), (5, 0), (0, 0)] {
            let p = pkt(ty, &[0xAA; 40][..len]);
            for _ in 0..4 {
                assert_eq!(
                    f.check(&p, 0, 5, 1),
                    Verdict::Forward,
                    "type {ty} len {len}"
                );
            }
        }
        assert_eq!(used(&f), 0);
        // A payload_len beyond the buffer must not panic either.
        let mut p = pkt(5, &[1]);
        p.payload_len = 255;
        let _ = f.check(&p, 0, 5, 1);
    }

    #[test]
    fn fuzz_random_packets() {
        let mut f = FloodFilter::new();
        let mut s: u64 = 0x1234_5678_9abc_def0;
        let mut next = || {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            s
        };
        let mut now = 0u32;
        for _ in 0..20_000 {
            let mut p = Packet::new();
            p.header = next() as u8;
            p.transport_codes = [next() as u16, next() as u16];
            p.payload_len = match next() % 4 {
                0 => (next() % 6) as u8,
                1 => (next() % 40) as u8,
                _ => next() as u8,
            };
            for b in p.payload.iter_mut() {
                *b = next() as u8;
            }
            now = now.wrapping_add((next() % 100_000) as u32);
            let gap = (next() % 4) as u16;
            let rate = (next() % 4) as u8;
            let v = f.check(&p, now, gap, rate);
            if gap == 0 && rate == 0 {
                assert_eq!(v, Verdict::Forward);
            }
        }
    }

    #[test]
    fn size() {
        assert_eq!(core::mem::size_of::<FloodFilter>(), 32 * 12 + 16);
    }
}
