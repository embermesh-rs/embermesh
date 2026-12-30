//! The listen-before-talk slot draw (ZephCore `mesh/LbtBackoff.h`).
//!
//! Every forward and every retry after a busy channel waits a random whole number of LBT slots,
//! counted from the end of a reception. The window grows with the contention estimate (the copies
//! heard per forward), which neighbours share, never with this node's own refusals: only the
//! loser would widen, and lose the next gap too.

use core::fmt;

use meshcore::dispatcher::LbtStats;
use meshcore::rng::Rng;

/// Smallest window in slots, also the one in use before the estimate has warmed up. Two forwarders
/// of the same packet that draw the same slot send at once and lose it for a node that hears only
/// them: 1 time in 16 (ZephCore 1.19.2; it was 10 slots).
pub const LBT_BACKOFF_SLOTS: u32 = 16;
/// Largest window in slots, for dense sites.
pub const LBT_BACKOFF_SLOTS_MAX: u32 = 64;
/// Slot width in ms when the radio cannot tell (no symbol time known).
pub const LBT_BACKOFF_SLOT_FALLBACK_MS: u32 = 10;

/// Window in slots for a contention estimate, `None` when it is not known yet: `2 * est + 2`
/// within [`LBT_BACKOFF_SLOTS`] and [`LBT_BACKOFF_SLOTS_MAX`] (`lbtBackoffSlots`).
pub fn lbt_backoff_slots(est: Option<f32>) -> u32 {
    match est {
        // The cast truncates (and saturates), as the C cast does within the range.
        Some(est) if est > 0.0 => ((2.0 * est) as u32)
            .saturating_add(2)
            .clamp(LBT_BACKOFF_SLOTS, LBT_BACKOFF_SLOTS_MAX),
        _ => LBT_BACKOFF_SLOTS,
    }
}

/// A delay of 1 to `window_ms / slot_ms` (at least 2) whole slots, from any uniformly random
/// `rnd` (`lbtBackoffDelayMs`; the product wraps, as there). A slot of 0 is [`LBT_BACKOFF_SLOT_FALLBACK_MS`].
pub fn lbt_backoff_delay_ms(window_ms: u32, slot_ms: u32, rnd: u32) -> u32 {
    let slot_ms = slot_or_fallback(slot_ms);
    let slots = (window_ms / slot_ms).max(2);
    slot_ms.wrapping_mul(1 + rnd % slots)
}

/// One slot draw for a window of `window_slots` slots (`Mesh::getCADFailRetryDelay`): exactly one
/// `next_int` call, over the whole `u32` range.
pub fn lbt_draw_ms(rng: &mut dyn Rng, slot_ms: u32, window_slots: u32) -> u32 {
    let rnd = rng.next_int(0, u32::MAX);
    lbt_backoff_delay_ms(lbt_window_ms(slot_ms, window_slots), slot_ms, rnd)
}

/// Length in ms of a window of `window_slots` slots, the widest [`lbt_draw_ms`] (`getLbtWindowMs`).
pub const fn lbt_window_ms(slot_ms: u32, window_slots: u32) -> u32 {
    slot_or_fallback(slot_ms).wrapping_mul(window_slots)
}

/// What is left of a forward's draw `lag_ms` after the reception that carried it ended
/// (`Mesh::computeForwardDelay`). At least 1 ms, so the queue always schedules a wake.
pub const fn forward_delay_ms(draw_ms: u32, lag_ms: u32) -> u32 {
    if draw_ms > lag_ms {
        draw_ms - lag_ms
    } else {
        1
    }
}

/// Delay of a node-discovery answer: 0 to 10 airtimes, since every node in range answers at
/// once. This is MeshCore's spread, not the forward's slot draw.
pub fn discover_reply_delay_ms(rng: &mut dyn Rng, airtime_ms: u32) -> u32 {
    let max = airtime_ms.saturating_mul(5) / 2 + 1;
    rng.next_int(0, max).saturating_mul(4)
}

/// The dispatcher's half of `get lbt.stats` (`Dispatcher::formatLbtStatus`): the refusal streak,
/// the longest one, the refusals in the streak and the packets `cad.ceiling` sent. The radio's
/// counters follow it.
pub fn format_lbt_status(s: &LbtStats, out: &mut dyn fmt::Write) -> fmt::Result {
    write!(
        out,
        "streak:{}ms max:{}ms ref:{} ceil:{}",
        s.streak_ms, s.max_ms, s.refusals, s.forced
    )
}

const fn slot_or_fallback(slot_ms: u32) -> u32 {
    if slot_ms == 0 {
        LBT_BACKOFF_SLOT_FALLBACK_MS
    } else {
        slot_ms
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit::XorShiftRng;

    #[test]
    fn window_follows_the_estimate_within_its_bounds() {
        for (est, want) in [
            (None, 16),
            (Some(-1.0), 16),
            (Some(0.0), 16),
            (Some(f32::NAN), 16),
            (Some(0.5), 16),
            (Some(4.0), 16),
            (Some(4.49), 16),
            (Some(4.5), 16),
            (Some(7.0), 16),
            (Some(7.49), 16),
            (Some(7.5), 17),
            (Some(10.0), 22),
            (Some(30.9), 63),
            (Some(31.0), 64),
            (Some(63.9), 64),
            (Some(255.0), 64),
            (Some(f32::INFINITY), 64),
        ] {
            assert_eq!(lbt_backoff_slots(est), want, "{est:?}");
        }
    }

    #[test]
    fn delay_is_whole_slots_within_the_window() {
        assert_eq!(lbt_backoff_delay_ms(120, 12, 0), 12);
        assert_eq!(lbt_backoff_delay_ms(120, 12, 9), 120);
        assert_eq!(lbt_backoff_delay_ms(120, 12, 10), 12);
        // Unknown slot width: 10 ms.
        assert_eq!(lbt_backoff_delay_ms(100, 0, 3), 40);
        // Never fewer than two slots.
        assert_eq!(lbt_backoff_delay_ms(0, 12, 1), 24);
        assert_eq!(lbt_backoff_delay_ms(0, 12, 2), 12);
        assert_eq!(lbt_backoff_delay_ms(u32::MAX, 1, u32::MAX - 1), u32::MAX);
        assert_eq!(lbt_backoff_delay_ms(0, u32::MAX, 1), u32::MAX - 1);
    }

    #[test]
    fn draw_covers_every_slot_and_takes_four_random_bytes() {
        struct Counting(XorShiftRng, usize);
        impl Rng for Counting {
            fn fill_bytes(&mut self, dest: &mut [u8]) {
                self.1 += dest.len();
                self.0.fill_bytes(dest);
            }
        }
        let mut rng = Counting(XorShiftRng(5), 0);
        let mut seen = [false; LBT_BACKOFF_SLOTS as usize];
        for _ in 0..500 {
            let d = lbt_draw_ms(&mut rng, 12, lbt_backoff_slots(None));
            assert!(d.is_multiple_of(12) && (12..=192).contains(&d), "{d}");
            seen[(d / 12 - 1) as usize] = true;
        }
        assert_eq!(seen, [true; 16]);
        assert_eq!(rng.1, 500 * 4);
        let d = lbt_draw_ms(&mut rng, 0, 10);
        assert!(d.is_multiple_of(10) && (10..=100).contains(&d), "{d}");
    }

    #[test]
    fn status_text() {
        let mut out = std::string::String::new();
        format_lbt_status(&LbtStats::default(), &mut out).unwrap();
        assert_eq!(out, "streak:0ms max:0ms ref:0 ceil:0");
        out.clear();
        let s = LbtStats {
            streak_ms: 5,
            max_ms: u32::MAX,
            refusals: 255,
            forced: 7,
        };
        format_lbt_status(&s, &mut out).unwrap();
        assert_eq!(out, "streak:5ms max:4294967295ms ref:255 ceil:7");
    }

    #[test]
    fn forward_delay_counts_from_the_reception_end() {
        assert_eq!(forward_delay_ms(120, 0), 120);
        assert_eq!(forward_delay_ms(120, 20), 100);
        assert_eq!(forward_delay_ms(120, 119), 1);
        assert_eq!(forward_delay_ms(120, 120), 1);
        assert_eq!(forward_delay_ms(12, 2000), 1);
    }

    #[test]
    fn discover_reply_spreads_over_ten_airtimes() {
        let mut rng = XorShiftRng(9);
        for _ in 0..200 {
            let d = discover_reply_delay_ms(&mut rng, 50);
            assert!(d.is_multiple_of(4) && d <= 500, "{d}");
        }
        assert_eq!(discover_reply_delay_ms(&mut rng, 0), 0);
    }
}
