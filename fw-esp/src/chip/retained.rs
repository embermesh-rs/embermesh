//! The retained wall clock and boot marker in RTC fast memory.
//!
//! Four words: three of clock (`em_app::clock::encode`: magic, time, check word) and one of boot
//! marker (magic, check byte, marker byte). The block is a `#[ram(unstable(rtc_fast, persistent))]`
//! static: esp-hal zeroes it only after a power-on reset (or when the chip reports no reset
//! reason), so it keeps its contents across a software reset, a panic reset, a watchdog reset and
//! deep sleep (the RTC fast memory stays powered then). After a power-on it reads all zero, which
//! neither the clock nor the marker accepts; a reset that interrupts the first zeroing could leave
//! noise, which the magics and check words reject. A clock that is well formed but more than 20
//! years past the build is refused as well (`em_app::clock::clamp_restored`).
//!
//! The hardware-free parts (the marker word and the clock estimate) are plain functions at the top
//! of this file, so the host tests compile them too; the block and its accessors are in `hw`.
//! Every accessor is a plain function: callers (the mesh hooks, the panic handler, the halts)
//! never touch the block. The one `unsafe` block of this module is the volatile access to it.

/// Words of the block: three of clock (`em_app::clock::encode`), one of boot marker.
pub(crate) const WORDS: usize = 4;
/// Index of the boot-marker word.
pub(crate) const MARK_WORD: usize = 3;
/// High half of the marker word: a magic that random RAM almost never matches.
pub(crate) const MARK_MAGIC: u32 = 0xB007_0000;

/// The marker word for marker byte `byte`: the magic, the byte's complement, the byte.
pub(crate) const fn mark_word(byte: u8) -> u32 {
    MARK_MAGIC | ((!byte as u32) << 8) | byte as u32
}

/// The marker byte held by `word`, if the word is a valid marker word (magic and check byte).
pub(crate) const fn mark_of(word: u32) -> Option<u8> {
    let byte = (word & 0xFF) as u8;
    let check = ((word >> 8) & 0xFF) as u8;
    if word & 0xFFFF_0000 == MARK_MAGIC && check == !byte {
        Some(byte)
    } else {
        None
    }
}

/// The best estimate of the current time: `last_secs` (the last stored time, 0 for none) plus the
/// whole seconds of uptime since `last_at_ms`, on the wrapping millisecond clock now at `now_ms`.
/// `None` if no time was ever stored. The caller still checks the result is storable.
pub(crate) const fn estimate(last_secs: u32, last_at_ms: u32, now_ms: u32) -> Option<u32> {
    if last_secs == 0 {
        return None;
    }
    let elapsed_ms = now_ms.wrapping_sub(last_at_ms);
    Some(last_secs.saturating_add(elapsed_ms / 1000))
}

#[cfg(target_os = "none")]
pub use hw::*;

#[cfg(target_os = "none")]
mod hw {
    use core::sync::atomic::{AtomicU32, Ordering};

    use em_app::clock::{decode, encode, is_storable};
    use embassy_time::Instant;
    use esp_hal::ram;

    use super::{MARK_WORD, WORDS, estimate, mark_of, mark_word};

    /// The block. `static mut` because the volatile accesses in [`word`] are its only users; it is
    /// never referenced, only addressed through a raw pointer. `persistent`: no initialiser runs
    /// after the first power-on zeroing (the `[0; WORDS]` is not loaded), and `[u32; WORDS]` is
    /// valid for any bit pattern.
    #[allow(unsafe_code)] // `ram` places it with `#[unsafe(link_section)]`.
    #[ram(unstable(rtc_fast, persistent))]
    static mut RETAINED: [u32; WORDS] = [0; WORDS];

    /// The last time passed to [`store`] and the uptime in milliseconds when it was.
    static LAST_SECS: AtomicU32 = AtomicU32::new(0);
    static LAST_AT_MS: AtomicU32 = AtomicU32::new(0);

    fn now_ms() -> u32 {
        // The wrapping millisecond clock the mesh uses.
        Instant::now().as_millis() as u32
    }

    /// Reads word `i` of the block, and, if `new` is given, replaces it. This is the one `unsafe`
    /// block of the module.
    #[allow(unsafe_code)] // Volatile access to the RTC RAM block, see the SAFETY comment.
    fn word(i: usize, new: Option<u32>) -> u32 {
        assert!(i < WORDS, "retained word index out of range");
        let base = (&raw mut RETAINED).cast::<u32>();
        // SAFETY: `base` points at the 16-byte, 4-byte aligned static `RETAINED` in RTC fast
        // memory (data bus address, word access), which is only ever accessed through this
        // function's volatile reads and writes (no references to it exist), and `i < WORDS`
        // (asserted above). Only core 0 runs this firmware; an interrupt or a scheduler switch
        // between two calls can at worst mix a clock block from two writers, which the check word
        // then rejects (the clock is lost, never wrong). Any bit pattern is a valid `u32`: noise
        // is rejected by the magics and check words of `decode` and `mark_of`.
        unsafe {
            let old = base.add(i).read_volatile();
            if let Some(w) = new {
                base.add(i).write_volatile(w);
            }
            old
        }
    }

    /// Reads the three clock words, and, if `new` is given, replaces them.
    fn access(new: Option<[u32; 3]>) -> [u32; 3] {
        let mut old = [0u32; 3];
        for (i, slot) in old.iter_mut().enumerate() {
            *slot = word(i, new.map(|w| w[i]));
        }
        old
    }

    /// The boot marker byte, if the marker word is intact.
    pub fn load_mark() -> Option<u8> {
        mark_of(word(MARK_WORD, None))
    }

    /// Stores the marker byte (0 for "no marker"; that is a valid, empty marker).
    pub fn store_mark(byte: u8) {
        word(MARK_WORD, Some(mark_word(byte)));
    }

    /// The time saved before the last reset, if the retained block is intact and plausible.
    pub fn load() -> Option<u32> {
        decode(access(None))
    }

    /// Saves `t` (Unix seconds) in the retained block. A time outside `em_app::clock::is_storable`
    /// (not after 2026-03-01, or more than 20 years past the build) is refused.
    pub fn store(t: u32) {
        if !is_storable(t, crate::BUILD_EPOCH) {
            return;
        }
        LAST_AT_MS.store(now_ms(), Ordering::Relaxed);
        LAST_SECS.store(t, Ordering::Relaxed);
        access(Some(encode(t)));
    }

    /// Saves the best estimate of the current time: the last stored time plus the uptime since.
    /// Does nothing if no time was stored in this run. For the panic handler and the halts, which
    /// have no wall clock at hand.
    pub fn store_estimate() {
        let Some(est) = estimate(
            LAST_SECS.load(Ordering::Relaxed),
            LAST_AT_MS.load(Ordering::Relaxed),
            now_ms(),
        ) else {
            return;
        };
        // Never encode an implausible time, whatever the statics held.
        if is_storable(est, crate::BUILD_EPOCH) {
            access(Some(encode(est)));
        }
    }

    /// The raw words of the retained block, for `em_app::clock::restore` at boot.
    ///
    /// A restored time is never earlier than the build epoch (the firmware cannot have run before
    /// it was built), and one more than 20 years past it is rejected, so a stale or
    /// corrupted-but-valid block cannot pull the clock before the build or far into the future.
    pub fn load_words() -> [u32; 3] {
        em_app::clock::clamp_restored(access(None), crate::BUILD_EPOCH)
    }
}

#[cfg(all(test, not(target_os = "none")))]
mod tests {
    use super::*;

    #[test]
    fn marker_round_trips_every_byte() {
        for b in 0..=u8::MAX {
            assert_eq!(mark_of(mark_word(b)), Some(b), "byte {b:#x}");
        }
    }

    #[test]
    fn power_on_zero_and_erased_words_hold_no_marker() {
        assert_eq!(mark_of(0), None);
        assert_eq!(mark_of(u32::MAX), None);
        // The magic with a wrong check byte.
        assert_eq!(mark_of(MARK_MAGIC), None);
        assert_eq!(mark_of(MARK_MAGIC | 0x00A5), None);
    }

    #[test]
    fn any_single_bit_flip_is_rejected() {
        for b in [0u8, 1, 0xA5, 0xFF] {
            let w = mark_word(b);
            for bit in 0..32 {
                assert_eq!(mark_of(w ^ (1 << bit)), None, "byte {b:#x} bit {bit}");
            }
        }
    }

    #[test]
    fn estimate_needs_a_stored_time() {
        assert_eq!(estimate(0, 0, 123_456), None);
        assert_eq!(estimate(0, 5, 5), None);
    }

    #[test]
    fn estimate_adds_whole_seconds_of_uptime() {
        assert_eq!(estimate(1_800_000_000, 1_000, 1_000), Some(1_800_000_000));
        assert_eq!(estimate(1_800_000_000, 1_000, 1_999), Some(1_800_000_000));
        assert_eq!(estimate(1_800_000_000, 1_000, 2_000), Some(1_800_000_001));
        assert_eq!(estimate(1_800_000_000, 0, 61_500), Some(1_800_000_061));
    }

    #[test]
    fn estimate_survives_the_millisecond_wrap() {
        // Stored 1 s before the 49.7-day wrap, read 2.5 s later.
        let at = u32::MAX - 999;
        assert_eq!(estimate(1_800_000_000, at, 1_500), Some(1_800_000_002));
    }

    #[test]
    fn estimate_saturates() {
        assert_eq!(estimate(u32::MAX - 1, 0, 10_000), Some(u32::MAX));
    }

    #[test]
    fn layout_is_four_words_with_the_marker_last() {
        assert_eq!(WORDS, 4);
        assert_eq!(MARK_WORD, WORDS - 1);
    }
}
