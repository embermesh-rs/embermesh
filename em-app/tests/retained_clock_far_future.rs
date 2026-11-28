//! Regression: the retained clock restored as 16 Jan 2091 (3819800313) on the first boot after
//! an SWD flash of the nRF54L15.
//!
//! The block was not RAM noise: it was a well-formed `encode(t)` written by the firmware's own
//! HardFault path (`record_and_reset` -> `retained::store_estimate`). On the nRF54L15 the probe-rs
//! flash algorithm's final breakpoint escalates to HardFault (HFSR.DEBUGEVT, PC in the loader at
//! 0x2000001C) after the new image has been written, and the CPU vectors into the *new* image's
//! handler before its startup code has run. `store_estimate` then encodes whatever the RAM at
//! `LAST_SECS`/`LAST_AT_MS` held. The magic and check word cannot reject that block (it was
//! encoded by `encode`), and `decode` has only a lower bound, so the boot path restored it.
//!
//! This test pins the boot path's acceptance rule: a block whose time is implausibly far past the
//! build is not restored. It fails until the restore gets an upper bound.

use em_app::clock::{MIN_VALID_TIME, clamp_restored, decode, encode};

/// The affected images' build time (27 Nov 2026), the `BUILD_EPOCH` floor of `retained::load_words`.
const BUILD_EPOCH: u32 = 1_795_700_000;

/// The value the affected repeater restored ("clock restored from retained RAM: 3819800313").
const U7_RESTORED: u32 = 3_819_800_313;

/// The fw-nrf boot path: `em_app::clock::restore(wall, retained::load_words())`, where
/// `load_words` is `clamp_restored(raw, BUILD_EPOCH)`.
fn restored(raw: [u32; 3]) -> Option<u32> {
    decode(clamp_restored(raw, BUILD_EPOCH))
}

#[test]
fn a_well_formed_block_from_2091_is_not_restored() {
    const { assert!(U7_RESTORED > MIN_VALID_TIME) };
    assert_eq!(restored(encode(U7_RESTORED)), None);
}

#[test]
fn a_well_formed_block_near_u32_max_is_not_restored() {
    assert_eq!(restored(encode(u32::MAX - 1)), None);
}

#[test]
fn a_plausible_block_is_still_restored() {
    // A clock saved a few days after the build must still survive a reset or a reflash.
    let t = BUILD_EPOCH + 5 * 86_400;
    assert_eq!(restored(encode(t)), Some(t));
    // And one saved before the build is still raised to the build time.
    assert_eq!(restored(encode(MIN_VALID_TIME + 10)), Some(BUILD_EPOCH));
}
