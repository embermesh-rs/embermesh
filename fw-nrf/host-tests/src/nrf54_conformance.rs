//! `get pwrmgt.bootreason` labels on the nRF54L15 against ZephCore 1.18.2.
//!
//! Reference, read exactly:
//! - ZephCore `helpers/boot_info.c` `s_labels[]` (the label per hwinfo `RESET_*` bit, in that
//!   table order) and `zephcore_boot_reset_cause_str` (labels joined by spaces, no `POR` added).
//! - ZephCore `adapters/board/ZephyrBoard.cpp` `getResetReasonString`: an empty label string
//!   becomes `Unknown`.
//! - Zephyr 4.x `drivers/hwinfo/hwinfo_nrf.c` `z_impl_hwinfo_get_reset_cause`: the nRF54L bit to
//!   `RESET_*` mapping (GRTC gives `RESET_CLOCK`, SECTAMPER gives `RESET_SECURITY`, and `RESET_POR`
//!   is set only under `NRF_RESETINFO` or VBUS, neither of which the nRF54L has).
//!   Zephyr `include/zephyr/drivers/hwinfo.h`: `RESET_CLOCK` BIT(11), `RESET_SECURITY` BIT(6).
//!
//! `cargo test --manifest-path fw-nrf/host-tests/Cargo.toml --target x86_64-unknown-linux-gnu -- --include-ignored`

use crate::pure::reset::{NRF54L_LABELS, reset_reason_text_por};

const RESETPIN: u32 = 1 << 0;
const SREQ: u32 = 1 << 6;
const LOCKUP: u32 = 1 << 7;
const OFF: u32 = 1 << 8;
const LPCOMP: u32 = 1 << 9;
const DIF: u32 = 1 << 10;
const GRTC: u32 = 1 << 11;
const NFC: u32 = 1 << 12;
const SECTAMPER: u32 = 1 << 13;
const DOG0: u32 = 1 << 1;
const CTRLAPHARD: u32 = 1 << 4;

fn text(reasons: u32) -> heapless::String<112> {
    reset_reason_text_por::<false>(NRF54L_LABELS, reasons, None)
}

#[test]
fn pin_software_lockup_watchdog_debug_lowpower_match_zephcore() {
    // boot_info.c s_labels: PIN, SOFTWARE, WATCHDOG, DEBUG, LOWPOWER, LOCKUP; hwinfo_nrf.c maps
    // RESETPIN, SREQ, DOG0, DIF/CTRLAP*, OFF/LPCOMP/NFC, LOCKUP onto them.
    assert_eq!(text(RESETPIN).as_str(), "PIN");
    assert_eq!(text(SREQ).as_str(), "SOFTWARE");
    assert_eq!(text(DOG0).as_str(), "WATCHDOG");
    assert_eq!(text(DIF).as_str(), "DEBUG");
    assert_eq!(text(CTRLAPHARD).as_str(), "DEBUG");
    assert_eq!(text(OFF).as_str(), "LOWPOWER");
    assert_eq!(text(LPCOMP | NFC).as_str(), "LOWPOWER");
    assert_eq!(text(LOCKUP).as_str(), "LOCKUP");
}

#[test]
fn grtc_reads_clock_as_zephcore() {
    assert_eq!(text(GRTC).as_str(), "CLOCK");
}

#[test]
fn sectamper_reads_security_as_zephcore() {
    assert_eq!(text(SECTAMPER).as_str(), "SECURITY");
}

#[test]
fn no_reset_bit_reads_unknown_as_zephcore() {
    assert_eq!(text(0).as_str(), "Unknown");
}
