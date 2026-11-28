//! Retained wall-clock codec and sink (D58, P4-DESIGN section 7). Pure; the retained RAM itself
//! lives in `fw-nrf`.

use embermesh::clock::{RtcSink, WallClock};
use meshcore::time::{MillisClock, RtcClock, TimeSource};

/// Magic word of the retained block.
const MAGIC: u32 = 0xAA55_CC33;

/// Earliest time accepted from the retained block (Unix seconds, 2026-03-01).
pub const MIN_VALID_TIME: u32 = 1_772_323_200;

/// How far past the build epoch a retained time may lie and still be believed: 20 years of
/// 365 days. A block encoded from uninitialised RAM (U7 bug 2: 16 Jan 2091) is well formed, so
/// only a bound on the value can reject it.
pub const MAX_AHEAD_SECS: u32 = 20 * 365 * 86_400;

/// The latest time believed for firmware built at `build_epoch` ([`MAX_AHEAD_SECS`] later).
pub const fn max_valid(build_epoch: u32) -> u32 {
    build_epoch.saturating_add(MAX_AHEAD_SECS)
}

/// Whether `t` may be kept in the retained block: after [`MIN_VALID_TIME`] and not past
/// [`max_valid`]`(build_epoch)`.
pub const fn is_storable(t: u32, build_epoch: u32) -> bool {
    t > MIN_VALID_TIME && t <= max_valid(build_epoch)
}

/// The retained block for time `t`: `[MAGIC, t, MAGIC.rotate_left(7) ^ !t]`.
pub const fn encode(t: u32) -> [u32; 3] {
    [MAGIC, t, MAGIC.rotate_left(7) ^ !t]
}

/// The time held by a retained block, if the block is intact and the time is plausible
/// (`t > MIN_VALID_TIME`).
pub const fn decode(words: [u32; 3]) -> Option<u32> {
    let t = words[1];
    if words[0] == MAGIC && words[2] == MAGIC.rotate_left(7) ^ !t && t > MIN_VALID_TIME {
        Some(t)
    } else {
        None
    }
}

/// Restores the wall clock from a retained block read at boot: if the block is intact and
/// plausible, the clock is set to it as [`TimeSource::ClockReboot`] (allowed to step) and the
/// time is returned. A damaged or implausible block leaves the clock alone.
pub fn restore<M: MillisClock, S: RtcSink>(
    wall: &mut WallClock<M, S>,
    words: [u32; 3],
) -> Option<u32> {
    let t = decode(words)?;
    // `ClockReboot` may step in either direction, so the set cannot be refused.
    wall.set(t, TimeSource::ClockReboot).ok()?;
    Some(t)
}

/// Raises a valid retained block's time to at least `floor` (the build epoch); a time past
/// [`max_valid`]`(floor)` is rejected (all-zero words, which [`decode`] refuses); an invalid
/// block is returned unchanged, so [`restore`] still rejects it.
pub fn clamp_restored(words: [u32; 3], floor: u32) -> [u32; 3] {
    match decode(words) {
        Some(t) if t > max_valid(floor) => [0; 3],
        Some(t) if t < floor => encode(floor),
        _ => words,
    }
}

/// An [`RtcSink`] that hands every accepted clock set to a store function (the retained RAM).
#[derive(Clone, Copy, Debug)]
pub struct RetainedSink {
    /// Stores `t` (Unix seconds) in retained memory.
    pub store: fn(u32),
}

impl RtcSink for RetainedSink {
    fn write(&mut self, t: u32) {
        (self.store)(t);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clamp_raises_an_early_time_and_keeps_the_rest() {
        let build = 1_790_000_000;
        // Earlier than the build: raised to it.
        assert_eq!(
            decode(clamp_restored(encode(1_780_000_000), build)),
            Some(build)
        );
        // Later or equal: untouched.
        let w = encode(1_800_000_000);
        assert_eq!(clamp_restored(w, build), w);
        let w = encode(build);
        assert_eq!(clamp_restored(w, build), w);
        // Invalid block: untouched (and still rejected).
        let junk = [1, 2, 3];
        assert_eq!(clamp_restored(junk, build), junk);
        assert_eq!(decode(clamp_restored(junk, build)), None);
    }

    #[test]
    fn clamp_rejects_a_time_far_past_the_build() {
        let build = 1_795_700_000;
        let top = max_valid(build);
        assert_eq!(top, build + 630_720_000);
        assert_eq!(decode(clamp_restored(encode(top), build)), Some(top));
        assert_eq!(decode(clamp_restored(encode(top + 1), build)), None);
        assert_eq!(decode(clamp_restored(encode(u32::MAX - 1), build)), None);
        // A build epoch near the end of u32 saturates instead of wrapping.
        assert_eq!(max_valid(u32::MAX), u32::MAX);
    }

    #[test]
    fn storable_times_are_bounded_both_ways() {
        let build = 1_795_700_000;
        assert!(!is_storable(0, build));
        assert!(!is_storable(MIN_VALID_TIME, build));
        assert!(is_storable(MIN_VALID_TIME + 1, build));
        assert!(is_storable(max_valid(build), build));
        assert!(!is_storable(max_valid(build) + 1, build));
        assert!(!is_storable(3_819_800_313, build));
    }

    #[test]
    fn round_trip() {
        let t = 1_800_000_000;
        assert_eq!(decode(encode(t)), Some(t));
    }

    #[test]
    fn rejects_damage_and_implausible_times() {
        let mut w = encode(1_800_000_000);
        w[0] ^= 1;
        assert_eq!(decode(w), None);
        let mut w = encode(1_800_000_000);
        w[2] ^= 1 << 31;
        assert_eq!(decode(w), None);
        let mut w = encode(1_800_000_000);
        w[1] += 1;
        assert_eq!(decode(w), None);
        assert_eq!(decode([0; 3]), None);
        assert_eq!(decode(encode(MIN_VALID_TIME)), None);
        assert_eq!(decode(encode(MIN_VALID_TIME + 1)), Some(MIN_VALID_TIME + 1));
        assert_eq!(decode(encode(0)), None);
    }

    #[test]
    fn restore_sets_the_clock_from_a_valid_block() {
        use core::cell::Cell;
        #[derive(Clone, Copy)]
        struct Ms<'a>(&'a Cell<u32>);
        impl MillisClock for Ms<'_> {
            fn millis(&self) -> u32 {
                self.0.get()
            }
        }
        struct Counting<'a>(&'a Cell<u32>);
        impl RtcSink for Counting<'_> {
            fn write(&mut self, t: u32) {
                self.0.set(t);
            }
        }
        let ms = Cell::new(0);
        let written = Cell::new(0);
        let mut wall = WallClock::with_sink(Ms(&ms), Counting(&written), 0);
        assert_eq!(restore(&mut wall, [0; 3]), None);
        assert_eq!(wall.now(), 0);
        assert_eq!(
            restore(&mut wall, encode(1_800_000_000)),
            Some(1_800_000_000)
        );
        assert_eq!(wall.now(), 1_800_000_000);
        // The clock may step back at boot.
        assert_eq!(
            restore(&mut wall, encode(1_790_000_000)),
            Some(1_790_000_000)
        );
        assert_eq!(wall.now(), 1_790_000_000);
        // A damaged block changes nothing.
        let mut bad = encode(1_900_000_000);
        bad[2] ^= 1;
        assert_eq!(restore(&mut wall, bad), None);
        assert_eq!(wall.now(), 1_790_000_000);
        assert_eq!(written.get(), 1_790_000_000);
    }

    #[test]
    fn sink_calls_store() {
        use core::sync::atomic::{AtomicU32, Ordering};
        static LAST: AtomicU32 = AtomicU32::new(0);
        fn store(t: u32) {
            LAST.store(t, Ordering::Relaxed);
        }
        let mut s = RetainedSink { store };
        s.write(42);
        assert_eq!(LAST.load(Ordering::Relaxed), 42);
    }
}
