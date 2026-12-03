//! Adaptive contention window: dupe-counting EMA and reactive backoff
//! (`src/ContentionTracker.cpp`).
//!
//! Hook mapping: [`ContentionTracker::track_retransmit`] when a flood retransmit is queued
//! (`on_forward_queued`), [`ContentionTracker::record_dupe_if_tracked`] plus
//! [`ContentionTracker::reactive_headroom`] from `on_flood_heard` (every flood, before dedup, as
//! `Mesh.cpp:171`; not `on_duplicate_heard`, which sees the inner packet of multipart ACKs whose
//! `hash32` differs),
//! [`ContentionTracker::flood_delay_factor`] from `initial_flood_jitter_ms` /
//! `retransmit_delay_ms` (see [`flood_jitter_max_ms`]), and [`ContentionTracker::tick`] with
//! [`ContentionTracker::ms_until_next_tick`] from `ms_until_maintenance`.

use meshcore::packet::Packet;

use super::{MAINTENANCE_IDLE, maintenance_sooner, maintenance_until};

const RING_SIZE: usize = 24;
const WINDOW_MS: u32 = 10_000;
const EMA_SHIFT: u32 = 3;
const WARMUP_PACKETS: u32 = 4;
const MIN_FLOOD_FACTOR: f32 = 0.40;
const MAX_FLOOD_FACTOR: f32 = 1.00;
const FLOOD_EST_HALFPOINT: f32 = 4.0;
const DEFAULT_BACKOFF_MULT: f32 = 0.2;
const REACTIVE_HARD_CAP_MS: u32 = 2000;
const STALE_MS: u32 = 300_000;
const DECAY_PERIOD_MS: u32 = 5000;
const MAX_DECAY_CATCHUP: u32 = 8;

/// FNV-1a 32-bit over the payload type and the first 8 payload bytes: ring correlation only,
/// not dedup (`computePacketHash32`).
pub fn packet_hash32(pkt: &Packet) -> u32 {
    let n = usize::from(pkt.payload_len).min(8).min(pkt.payload.len());
    let mut h: u32 = 0x811c_9dc5;
    for b in core::iter::once(pkt.payload_type()).chain(pkt.payload[..n].iter().copied()) {
        h = (h ^ u32::from(b)).wrapping_mul(0x0100_0193);
    }
    h
}

/// Upper bound of the random initial flood jitter in ms (`Mesh::computeAdaptiveFloodDelay`):
/// `5 * airtime * factor`, capped at 6 airtimes and 2000 ms. Callers add 20 ms plus
/// `rng.next_int(0, max + 1)`.
pub fn flood_jitter_max_ms(airtime_ms: u32, factor: f32) -> u32 {
    let max = (5.0 * airtime_ms as f32 * factor) as u32;
    max.min(airtime_ms.saturating_mul(6)).min(2000)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Entry {
    hash32: u32,
    first_seen_ms: u32,
    dupe_count: u8,
    reactive_added_ms: u16,
    active: bool,
}

/// Tracks our own flood retransmits and counts the duplicates heard for each.
#[derive(Clone, Debug, PartialEq)]
pub struct ContentionTracker {
    ring: [Entry; RING_SIZE],
    next_idx: usize,
    ema_x256: u32,
    finalized_count: u32,
    last_retransmit_ms: u32,
    last_decay_ms: u32,
    backoff_multiplier: f32,
}

impl Default for ContentionTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl ContentionTracker {
    /// An empty tracker with the default backoff multiplier (0.2 x airtime per dupe).
    pub const fn new() -> Self {
        let mut t = Self::blank();
        t.backoff_multiplier = DEFAULT_BACKOFF_MULT;
        t
    }

    /// An all-zero tracker (backoff multiplier 0) for a blank role in `.bss`;
    /// [`init_defaults`](Self::init_defaults) makes it equal to [`new`](Self::new).
    pub const fn blank() -> Self {
        Self {
            ring: [Entry {
                hash32: 0,
                first_seen_ms: 0,
                dupe_count: 0,
                reactive_added_ms: 0,
                active: false,
            }; RING_SIZE],
            next_idx: 0,
            ema_x256: 0,
            finalized_count: 0,
            last_retransmit_ms: 0,
            last_decay_ms: 0,
            backoff_multiplier: 0.0,
        }
    }

    /// Sets the non-zero defaults of a [`blank`](Self::blank) tracker.
    pub fn init_defaults(&mut self) {
        self.backoff_multiplier = DEFAULT_BACKOFF_MULT;
    }

    fn find(&self, hash32: u32) -> Option<usize> {
        self.ring
            .iter()
            .position(|e| e.active && e.hash32 == hash32)
    }

    fn finalize(&mut self, idx: usize) {
        if !self.ring[idx].active {
            return;
        }
        let sample = u32::from(self.ring[idx].dupe_count) << 8;
        let diff = sample as i32 - self.ema_x256 as i32;
        self.ema_x256 = if self.finalized_count == 0 {
            sample
        } else if self.finalized_count < WARMUP_PACKETS {
            (self.ema_x256 as i32).wrapping_add(diff >> 1) as u32
        } else {
            (self.ema_x256 as i32).wrapping_add(diff >> EMA_SHIFT) as u32
        };
        self.finalized_count = self.finalized_count.saturating_add(1);
        self.ring[idx].active = false;
    }

    /// Starts tracking our retransmit of `hash32`; evicts (and finalizes) the oldest slot if full.
    pub fn track_retransmit(&mut self, hash32: u32, now_ms: u32) {
        self.last_retransmit_ms = now_ms;
        let i = self.next_idx;
        if self.ring[i].active {
            self.finalize(i);
        }
        self.ring[i] = Entry {
            hash32,
            first_seen_ms: now_ms,
            dupe_count: 0,
            reactive_added_ms: 0,
            active: true,
        };
        self.next_idx = (i + 1) % RING_SIZE;
    }

    /// Counts a duplicate of a tracked retransmit. `true` if it matched one inside the window;
    /// a match past the window is finalized and reports `false`.
    pub fn record_dupe_if_tracked(&mut self, hash32: u32, now_ms: u32) -> bool {
        let Some(idx) = self.find(hash32) else {
            return false;
        };
        if now_ms.wrapping_sub(self.ring[idx].first_seen_ms) > WINDOW_MS {
            self.finalize(idx);
            return false;
        }
        let e = &mut self.ring[idx];
        e.dupe_count = e.dupe_count.saturating_add(1);
        true
    }

    /// Takes the dupe count for `hash32` and stops tracking it, folding it into the EMA exactly
    /// once. `None` if it is not tracked.
    pub fn extract_dupe_count(&mut self, hash32: u32) -> Option<u8> {
        let idx = self.find(hash32)?;
        let count = self.ring[idx].dupe_count;
        self.finalize(idx);
        Some(count)
    }

    /// `backoff_multiplier * airtime`, clamped by the packet's remaining headroom (cap: 12
    /// airtimes, at most 2000 ms). 0 when the hash is untracked, the cap is reached or backoff is
    /// disabled.
    pub fn reactive_headroom(&self, hash32: u32, airtime_ms: u32) -> u16 {
        let Some(idx) = self.find(hash32) else {
            return 0;
        };
        let mut per_dupe = (self.backoff_multiplier * airtime_ms as f32) as u32;
        if per_dupe == 0 {
            return 0;
        }
        let cap = airtime_ms.saturating_mul(12).min(REACTIVE_HARD_CAP_MS);
        let added = u32::from(self.ring[idx].reactive_added_ms);
        if added >= cap {
            return 0;
        }
        per_dupe = per_dupe.min(cap - added);
        per_dupe.min(0xFFFF) as u16
    }

    /// Records `added_ms` of reactive deferral applied to `hash32` (saturating).
    pub fn add_reactive_extension(&mut self, hash32: u32, added_ms: u16) {
        if let Some(idx) = self.find(hash32) {
            let e = &mut self.ring[idx];
            e.reactive_added_ms = e.reactive_added_ms.saturating_add(added_ms);
        }
    }

    /// Finalizes expired entries and decays the EMA toward 0 after 5 minutes without a retransmit
    /// (one 1/8 step per 5 s of wall time, at most 8 per call).
    pub fn tick(&mut self, now_ms: u32) {
        for i in 0..RING_SIZE {
            if self.ring[i].active && now_ms.wrapping_sub(self.ring[i].first_seen_ms) > WINDOW_MS {
                self.finalize(i);
            }
        }
        if self.last_retransmit_ms != 0
            && now_ms.wrapping_sub(self.last_retransmit_ms) > STALE_MS
            && self.ema_x256 > 0
        {
            if self.last_decay_ms == 0 {
                // One full period in the past, so a step is applied on this call.
                self.last_decay_ms = now_ms.wrapping_sub(DECAY_PERIOD_MS);
            }
            for _ in 0..MAX_DECAY_CATCHUP {
                if now_ms.wrapping_sub(self.last_decay_ms) < DECAY_PERIOD_MS || self.ema_x256 == 0 {
                    break;
                }
                // At least 1, or the value sticks below 8, never rests, and the node keeps
                // waking every decay period.
                self.ema_x256 -= (self.ema_x256 >> EMA_SHIFT).max(1);
                self.last_decay_ms = self.last_decay_ms.wrapping_add(DECAY_PERIOD_MS);
            }
        } else {
            self.last_decay_ms = 0;
        }
    }

    /// Milliseconds until [`tick`](Self::tick) next has work, or [`MAINTENANCE_IDLE`].
    pub fn ms_until_next_tick(&self, now_ms: u32) -> u32 {
        let mut next = MAINTENANCE_IDLE;
        for e in self.ring.iter().filter(|e| e.active) {
            let deadline = e.first_seen_ms.wrapping_add(WINDOW_MS + 1);
            next = maintenance_sooner(next, maintenance_until(now_ms, deadline));
        }
        if self.last_retransmit_ms != 0 && self.ema_x256 > 0 {
            if now_ms.wrapping_sub(self.last_retransmit_ms) > STALE_MS {
                let t = if self.last_decay_ms == 0 {
                    0
                } else {
                    maintenance_until(now_ms, self.last_decay_ms.wrapping_add(DECAY_PERIOD_MS))
                };
                next = maintenance_sooner(next, t);
            } else {
                let stale_at = self.last_retransmit_ms.wrapping_add(STALE_MS + 1);
                next = maintenance_sooner(next, maintenance_until(now_ms, stale_at));
            }
        }
        next
    }

    /// The EMA of dupes per tracked retransmit.
    pub fn contention_estimate(&self) -> f32 {
        self.ema_x256 as f32 / 256.0
    }

    /// Saturating curve `MIN + (MAX-MIN) * est/(est+HALFPOINT)` in 0.40..=1.00; 0.5 until warmed up.
    pub fn flood_delay_factor(&self) -> f32 {
        if !self.is_warmed_up() {
            return 0.5;
        }
        let est = self.contention_estimate();
        if est <= 0.0 {
            return MIN_FLOOD_FACTOR;
        }
        (MIN_FLOOD_FACTOR
            + (MAX_FLOOD_FACTOR - MIN_FLOOD_FACTOR) * (est / (est + FLOOD_EST_HALFPOINT)))
            .min(MAX_FLOOD_FACTOR)
    }

    /// Whether enough samples have been folded in to trust the EMA.
    pub const fn is_warmed_up(&self) -> bool {
        self.finalized_count >= WARMUP_PACKETS
    }

    /// Sets the reactive backoff multiplier (0 disables reactive backoff).
    pub fn set_backoff_multiplier(&mut self, m: f32) {
        self.backoff_multiplier = m;
    }

    /// The reactive backoff multiplier.
    pub const fn backoff_multiplier(&self) -> f32 {
        self.backoff_multiplier
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A blank tracker has a zero multiplier until `init_defaults`, which makes it `new()`.
    #[test]
    fn blank_then_init_defaults_matches_new() {
        let mut c = ContentionTracker::blank();
        assert_eq!(c.backoff_multiplier(), 0.0);
        c.init_defaults();
        assert_eq!(c, ContentionTracker::new());
    }

    /// UNIT-CONTENTION-001.
    #[test]
    fn unit_contention_001_window_boundary_and_wrap() {
        let mut c = ContentionTracker::new();
        assert_eq!(c.ms_until_next_tick(100), MAINTENANCE_IDLE);
        c.track_retransmit(42, 0xFFFF_FFF0);
        assert_eq!(c.ms_until_next_tick(0xFFFF_FFF0), 10001);
        assert!(c.record_dupe_if_tracked(42, 0xFFFF_FFF0u32.wrapping_add(10000)));
        assert!(!c.record_dupe_if_tracked(42, 0xFFFF_FFF0u32.wrapping_add(10001)));
        assert_eq!(c.extract_dupe_count(42), None);
        assert_eq!(c.contention_estimate(), 1.0);
    }

    /// UNIT-CONTENTION-002.
    #[test]
    fn unit_contention_002_saturation_exactly_once() {
        let mut c = ContentionTracker::new();
        c.track_retransmit(1, 100);
        for _ in 0..300 {
            assert!(c.record_dupe_if_tracked(1, 101));
        }
        assert_eq!(c.extract_dupe_count(1), Some(255));
        assert_eq!(c.extract_dupe_count(1), None);
        assert_eq!(c.contention_estimate(), 255.0);
        assert!(!c.record_dupe_if_tracked(99, 101));
    }

    /// UNIT-CONTENTION-003.
    #[test]
    fn unit_contention_003_reactive_caps_and_disabled() {
        let mut c = ContentionTracker::new();
        c.track_retransmit(1, 100);
        c.set_backoff_multiplier(2.0);
        assert_eq!(c.reactive_headroom(1, 10), 20);
        c.add_reactive_extension(1, 115);
        assert_eq!(c.reactive_headroom(1, 10), 5);
        c.add_reactive_extension(1, 5);
        assert_eq!(c.reactive_headroom(1, 10), 0);
        c.track_retransmit(2, 100);
        c.add_reactive_extension(2, 1999);
        assert_eq!(c.reactive_headroom(2, 1000), 1);
        c.add_reactive_extension(2, 1);
        assert_eq!(c.reactive_headroom(2, 1000), 0);
        c.set_backoff_multiplier(0.0);
        assert_eq!(c.reactive_headroom(1, 1000), 0);
    }

    /// UNIT-CONTENTION-004.
    #[test]
    fn unit_contention_004_warmup_eviction_decay() {
        let mut c = ContentionTracker::new();
        assert_eq!(c.flood_delay_factor(), 0.5);
        for hash in 0..4 {
            c.track_retransmit(hash, 100);
            assert_eq!(c.extract_dupe_count(hash), Some(0));
        }
        assert!(c.is_warmed_up() && c.flood_delay_factor() == 0.4);
        let mut d = ContentionTracker::new();
        d.track_retransmit(100, 100);
        for _ in 0..8 {
            d.record_dupe_if_tracked(100, 101);
        }
        assert_eq!(d.extract_dupe_count(100), Some(8));
        d.tick(300_100);
        assert_eq!(d.contention_estimate(), 8.0);
        d.tick(300_101);
        assert_eq!(d.contention_estimate(), 7.0);
        for _ in 0..100 {
            d.tick(300_102);
        }
        assert_eq!(d.contention_estimate(), 7.0);
        d.tick(305_101);
        assert_eq!(d.contention_estimate(), 6.125);
        let mut e = ContentionTracker::new();
        for i in 0..25 {
            e.track_retransmit(i, 100);
        }
        assert_eq!(e.extract_dupe_count(0), None);
        assert_eq!(e.extract_dupe_count(1), Some(0));
    }

    /// UNIT-CONTENTION-005: stale decay reaches zero and the tracker goes idle.
    #[test]
    fn unit_contention_005_decay_rests_at_zero() {
        let mut c = ContentionTracker::new();
        c.track_retransmit(1, 100);
        for _ in 0..6 {
            c.record_dupe_if_tracked(1, 101);
        }
        assert_eq!(c.extract_dupe_count(1), Some(6));
        let mut now = 300_101u32;
        let mut ticks = 0;
        while ticks < 1000 {
            c.tick(now);
            let next = c.ms_until_next_tick(now);
            if next == MAINTENANCE_IDLE {
                break;
            }
            now += next.max(1);
            ticks += 1;
        }
        assert!(ticks < 200, "{ticks} ticks");
        assert_eq!(c.contention_estimate(), 0.0);
        assert_eq!(c.ms_until_next_tick(now + 3_600_000), MAINTENANCE_IDLE);
    }

    #[test]
    fn hash_covers_type_and_first_eight_bytes_only() {
        let mut p = Packet {
            payload_len: 20,
            ..Packet::default()
        };
        p.payload[..20].copy_from_slice(&[7; 20]);
        let h = packet_hash32(&p);
        p.payload[8] = 9;
        assert_eq!(packet_hash32(&p), h);
        p.payload[7] = 9;
        assert_ne!(packet_hash32(&p), h);
    }

    #[test]
    fn jitter_bound_caps() {
        assert_eq!(flood_jitter_max_ms(100, 0.4), 200);
        assert_eq!(flood_jitter_max_ms(100, 1.0), 500);
        assert_eq!(flood_jitter_max_ms(1000, 1.0), 2000);
        assert_eq!(flood_jitter_max_ms(0, 1.0), 0);
    }
}
