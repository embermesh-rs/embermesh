//! The retained wall clock and boot marker in RTC fast memory.
//!
//! Twelve words (the tenth keeps the handheld's Bluetooth update lock and is unused elsewhere, the eleventh holds the slew lead, the last says that a node hibernates on a low battery): three of clock (`em_app::clock::encode`: magic, time, check word), one of boot
//! marker (magic, check byte, marker byte), one OTA-mode request (magic, check byte, 1), which
//! the next boot takes and clears, and four of the OTA hotspot's key seed (three random words and
//! a check word), which the next boot takes and clears as well. The block is a `#[ram(unstable(rtc_fast, persistent))]`
//! static: esp-hal zeroes it only after a power-on reset (or when the chip reports no reset
//! reason), so it keeps its contents across a software reset, a panic reset, a watchdog reset and
//! deep sleep (the RTC fast memory stays powered then). After a power-on it reads all zero, which
//! neither the clock nor the marker accepts; a reset that interrupts the first zeroing could leave
//! noise, which the magics and check words reject. A clock that is well formed but more than 20
//! years past the build is refused as well (`em_app::clock::clamp_restored`).
//!
//! The hardware-free parts (the marker, request and key seed words) are plain functions at the top
//! of this file, so the host tests compile them too; the block and its accessors are in `hw`.
//! Every accessor is a plain function: callers (the mesh hooks, the panic handler, the halts)
//! never touch the block. The one `unsafe` block of this module is the volatile access to it.

/// Words of the block: three of clock (`em_app::clock::encode_now`), one of boot marker, one of OTA
/// request, four of OTA key seed, one of the handheld's Bluetooth update gate (unused on the
/// other images), one of slew lead and one of hibernation.
pub(crate) const WORDS: usize = 12;
/// Index of the handheld's Bluetooth update gate word (`BleGate::to_word`: its own magic and
/// check byte; anything else, such as power-on zero, is a clean gate).
#[cfg(feature = "handheld-ota")]
pub(crate) const BLE_GATE_WORD: usize = 9;
/// Index of the slew-lead word (`em_app::clock::encode_lead`). Older images do not know it.
/// Index 9 is the handheld's gate word, so this one sits after it on every image.
pub(crate) const LEAD_WORD: usize = 10;
/// Index of the hibernation word. Older images do not know it.
pub(crate) const HIBERNATE_WORD: usize = 11;
/// Index of the boot-marker word.
pub(crate) const MARK_WORD: usize = 3;
/// Index of the OTA-mode request word.
pub(crate) const OTA_WORD: usize = 4;
/// High half of the marker word: a magic that random RAM almost never matches.
pub(crate) const MARK_MAGIC: u32 = 0xB007_0000;
/// High half of the OTA request word (a different magic, so a marker word is never a request).
pub(crate) const OTA_MAGIC: u32 = 0x07A0_0000;
/// The OTA request word: the magic, the check byte (complement of 1) and 1.
pub(crate) const OTA_REQUEST: u32 = OTA_MAGIC | ((!1u8 as u32) << 8) | 1;

/// The hibernation word: its own magic, the check byte (complement of 1) and 1.
pub(crate) const HIBERNATING: u32 = 0x51EE_0000 | ((!1u8 as u32) << 8) | 1;

/// Index of the first OTA key seed word (three words, then the check word).
pub(crate) const KEY_WORD: usize = 5;
/// Index of the OTA key seed's check word.
pub(crate) const KEY_CHECK_WORD: usize = 8;
/// The constant the key seed's check word mixes in (no other word of the block uses it).
pub(crate) const KEY_MAGIC: u32 = 0x5EED_0A7A;

/// The check word of an OTA key seed. It detects noise and a half-written seed, not tampering
/// (the block is on-chip RAM).
pub(crate) const fn key_check(seed: [u32; 3]) -> u32 {
    KEY_MAGIC ^ seed[0].rotate_left(7) ^ seed[1].rotate_left(13) ^ seed[2].rotate_left(19)
}

/// The OTA key seed held by the four words `w` (three seed words, then the check word), if the
/// check word matches and the seed is not all zero (power-on RAM, a cleared seed).
pub(crate) const fn key_of(w: [u32; 4]) -> Option<[u32; 3]> {
    let seed = [w[0], w[1], w[2]];
    if (seed[0] | seed[1] | seed[2]) == 0 || w[3] != key_check(seed) {
        None
    } else {
        Some(seed)
    }
}

/// Whether `word` is exactly the OTA request word. Anything else (zero after a power-on, noise,
/// a cleared request) is no request.
pub(crate) const fn is_ota_request(word: u32) -> bool {
    word == OTA_REQUEST
}

/// Whether `word` is exactly the hibernation word. Anything else (zero after a power-on, noise)
/// is a node that was not hibernating.
pub(crate) const fn is_hibernating(word: u32) -> bool {
    word == HIBERNATING
}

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

#[cfg(target_os = "none")]
pub use hw::*;

#[cfg(target_os = "none")]
mod hw {
    use em_app::clock::{Keeper, Kept, decode};
    use embassy_time::Instant;
    use esp_hal::ram;

    use super::{
        HIBERNATE_WORD, HIBERNATING, KEY_CHECK_WORD, KEY_WORD, MARK_WORD, OTA_REQUEST, OTA_WORD,
        WORDS, is_hibernating, is_ota_request, key_check, key_of, mark_of, mark_word,
    };

    /// The block. `static mut` because the volatile accesses in [`word`] are its only users; it is
    /// never referenced, only addressed through a raw pointer. `persistent`: no initialiser runs
    /// after the first power-on zeroing (the `[0; WORDS]` is not loaded), and `[u32; WORDS]` is
    /// valid for any bit pattern.
    #[allow(unsafe_code)] // `ram` places it with `#[unsafe(link_section)]`.
    #[ram(unstable(rtc_fast, persistent))]
    static mut RETAINED: [u32; WORDS] = [0; WORDS];

    /// The time last kept in the block, for [`store_estimate`].
    static KEEPER: Keeper = Keeper::new();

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
        // SAFETY: `base` points at the `4 * WORDS`-byte, 4-byte aligned static `RETAINED` in RTC fast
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

    /// Takes the OTA-mode request: whether the previous run asked for this boot to run the OTA
    /// mode. The word is cleared, so the request holds for one boot only (a crash in OTA mode
    /// boots normally next).
    pub fn take_ota_request() -> bool {
        is_ota_request(word(OTA_WORD, Some(0)))
    }

    /// Asks the next boot to run the OTA mode. Call just before a deliberate reset.
    pub fn set_ota_request() {
        word(OTA_WORD, Some(OTA_REQUEST));
    }

    /// Whether the node was hibernating on a low battery until this boot. The word is cleared, so
    /// a crash in this boot does not leave a stale one.
    pub fn take_hibernating() -> bool {
        is_hibernating(word(HIBERNATE_WORD, Some(0)))
    }

    /// Tells the next boot that the node hibernates. Call just before the deep sleep.
    pub fn set_hibernating() {
        word(HIBERNATE_WORD, Some(HIBERNATING));
    }

    /// Stores the seed of the OTA hotspot's one-session WPA2 key for the next boot (with
    /// [`set_ota_request`]). The key itself is derived from it (`net::softap::passphrase`).
    pub fn set_ota_key(seed: [u32; 3]) {
        for (i, w) in seed.iter().enumerate() {
            word(KEY_WORD + i, Some(*w));
        }
        word(KEY_CHECK_WORD, Some(key_check(seed)));
    }

    /// Takes the OTA key seed: the words are cleared, so a seed serves one boot only.
    pub fn take_ota_key() -> Option<[u32; 3]> {
        let mut w = [0u32; 4];
        for (i, slot) in w.iter_mut().take(3).enumerate() {
            *slot = word(KEY_WORD + i, Some(0));
        }
        w[3] = word(KEY_CHECK_WORD, Some(0));
        key_of(w)
    }

    /// The time saved before the last reset, if the retained block is intact and plausible.
    pub fn load() -> Option<u32> {
        decode(access(None))
    }

    /// Writes the clock words and the slew-lead word.
    fn write(k: Kept) {
        access(Some(k.clock));
        word(super::LEAD_WORD, Some(k.lead));
    }

    /// Saves `t` (Unix seconds) in the retained block, and returns whether it did. A time outside `em_app::clock::is_storable`
    /// (not after 2026-03-01, or more than 20 years past the build) is refused.
    pub fn store(t: u32) -> bool {
        KEEPER
            .store(t, now_ms(), crate::BUILD_EPOCH)
            .map(write)
            .is_some()
    }

    /// An explicit clock set: [`store`], but a time too early to be kept discards the retained one.
    pub fn set(t: u32) {
        if let Some(k) = KEEPER.set(t, now_ms(), crate::BUILD_EPOCH) {
            write(k);
        }
    }

    /// Saves the part of a slew still to run (`lead_secs`, 0 for none) with the time `shown` that
    /// was stored with it, so a reset in the middle of a slew can resume it.
    pub fn store_lead(shown: u32, lead_secs: u32) {
        word(super::LEAD_WORD, Some(KEEPER.store_lead(shown, lead_secs)));
    }

    /// The slew-lead word, for `em_app::clock::restore_slew` at boot.
    pub fn load_lead_word() -> u32 {
        word(super::LEAD_WORD, None)
    }

    /// Saves the best estimate of the current time: the last stored time plus the uptime since.
    /// Does nothing if no time is kept from this run. For the panic handler and the halts, which
    /// have no wall clock at hand.
    pub fn store_estimate() {
        if let Some(k) = KEEPER.estimate(now_ms(), crate::BUILD_EPOCH) {
            write(k);
        }
    }

    /// The handheld's Bluetooth update gate word, as stored (decoded by `BleGate::from_word`).
    #[cfg(feature = "handheld-ota")]
    pub fn load_ble_gate_word() -> u32 {
        word(super::BLE_GATE_WORD, None)
    }

    /// Stores the handheld's Bluetooth update gate word.
    #[cfg(feature = "handheld-ota")]
    pub fn store_ble_gate_word(w: u32) {
        word(super::BLE_GATE_WORD, Some(w));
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
    fn layout_is_clock_marker_ota_request_then_key_seed() {
        assert_eq!(WORDS, 12);
        assert_eq!(MARK_WORD, 3);
        assert_eq!(OTA_WORD, 4);
        assert_eq!(KEY_WORD, OTA_WORD + 1);
        assert_eq!(KEY_CHECK_WORD, KEY_WORD + 3);
        assert_eq!(KEY_CHECK_WORD, 8);
        // The gate word (9), the slew word and the hibernation word come after the key seed.
        assert_eq!(LEAD_WORD, 10);
        assert_eq!(HIBERNATE_WORD, LEAD_WORD + 1);
        assert_eq!(HIBERNATE_WORD + 1, WORDS);
        assert!(LEAD_WORD > KEY_CHECK_WORD + 1);
    }

    #[test]
    fn key_seed_round_trips_and_rejects_noise() {
        let seed = [0x0123_4567, 0x89AB_CDEF, 0xDEAD_BEEF];
        let w = [seed[0], seed[1], seed[2], key_check(seed)];
        assert_eq!(key_of(w), Some(seed));
        // Power-on zero, a cleared seed, erased RAM.
        assert_eq!(key_of([0; 4]), None);
        assert_eq!(key_of([0, 0, 0, key_check([0; 3])]), None);
        assert_eq!(key_of([u32::MAX; 4]), None);
        // Any single bit flip in any word.
        for i in 0..4 {
            for bit in 0..32 {
                let mut x = w;
                x[i] ^= 1 << bit;
                assert_eq!(key_of(x), None, "word {i} bit {bit}");
            }
        }
    }

    #[test]
    fn ota_request_word_is_exact() {
        assert!(is_ota_request(OTA_REQUEST));
        assert_eq!(OTA_REQUEST, 0x07A0_FE01);
        // Power-on zero, erased RAM, a cleared request.
        assert!(!is_ota_request(0));
        assert!(!is_ota_request(u32::MAX));
        // Any single bit flip is rejected.
        for bit in 0..32 {
            assert!(!is_ota_request(OTA_REQUEST ^ (1 << bit)), "bit {bit}");
        }
        // No boot-marker word is a request.
        for b in 0..=u8::MAX {
            assert!(!is_ota_request(mark_word(b)), "marker {b:#x}");
        }
    }

    #[test]
    fn hibernation_word_is_exact() {
        assert!(is_hibernating(HIBERNATING));
        assert!(!is_hibernating(0) && !is_hibernating(u32::MAX));
        for bit in 0..32 {
            assert!(!is_hibernating(HIBERNATING ^ (1 << bit)), "bit {bit}");
        }
        // No other word of the block reads as one.
        assert!(!is_hibernating(OTA_REQUEST) && !is_ota_request(HIBERNATING));
        for b in 0..=u8::MAX {
            assert!(!is_hibernating(mark_word(b)), "marker {b:#x}");
        }
    }
}
