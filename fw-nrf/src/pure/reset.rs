//! Reset reason text as ZephCore prints it (`helpers/boot_info.c`, hints off): the labels of the
//! hwinfo `RESET_*` bits, space separated, in the order of the table there; `Unknown` if none.
//! Pure.

use core::fmt::Write;

use heapless::String;

use super::panic_mark::{PanicMark, ResetClasses};

/// RESETREAS bits of the nRF52840 (product specification).
const RESETPIN: u32 = 1 << 0;
const DOG: u32 = 1 << 1;
const SREQ: u32 = 1 << 2;
const LOCKUP: u32 = 1 << 3;
const OFF: u32 = 1 << 16;
const LPCOMP: u32 = 1 << 17;
const DIF: u32 = 1 << 18;
const NFC: u32 = 1 << 19;

/// Zephyr's nRF hwinfo maps the bits to `RESET_*` flags: RESETPIN to PIN, DOG to WATCHDOG, SREQ
/// to SOFTWARE, LOCKUP to CPU_LOCKUP, OFF/LPCOMP/NFC to LOW_POWER_WAKE and DIF to DEBUG; no bit at
/// all is a power-on reset ([`reset_reason_text`] prints `POR` for no bit). VBUS has no
/// label in ZephCore's table. Listed here in the order of ZephCore's `s_labels`.
pub const NRF52_LABELS: &[(&str, u32)] = &[
    ("PIN", RESETPIN),
    ("SOFTWARE", SREQ),
    ("WATCHDOG", DOG),
    ("DEBUG", DIF),
    ("LOWPOWER", OFF | LPCOMP | NFC),
    ("LOCKUP", LOCKUP),
];

/// RESETREAS bits of the nRF54L15 (`nrf-pac` `reset::regs::Resetreas`).
mod nrf54l {
    pub const RESETPIN: u32 = 1 << 0;
    pub const DOG0: u32 = 1 << 1;
    pub const DOG1: u32 = 1 << 2;
    pub const CTRLAPSOFT: u32 = 1 << 3;
    pub const CTRLAPHARD: u32 = 1 << 4;
    pub const CTRLAPPIN: u32 = 1 << 5;
    pub const SREQ: u32 = 1 << 6;
    pub const LOCKUP: u32 = 1 << 7;
    pub const OFF: u32 = 1 << 8;
    pub const LPCOMP: u32 = 1 << 9;
    pub const DIF: u32 = 1 << 10;
    pub const GRTC: u32 = 1 << 11;
    pub const NFC: u32 = 1 << 12;
    pub const SECTAMPER: u32 = 1 << 13;
}

/// The nRF54L15 table, in the same label order. Both watchdogs are WATCHDOG; the CTRL-AP resets
/// (a debugger's) join DIF under DEBUG; the System OFF wake sources (OFF, LPCOMP, NFC) are
/// LOWPOWER; GRTC is CLOCK and SECTAMPER is SECURITY (Zephyr `hwinfo_nrf.c`). There is no POR
/// entry: on the nRF54L hwinfo sets POR only under `NRF_RESETINFO` or VBUS, so no bit reads
/// `Unknown`.
pub const NRF54L_LABELS: &[(&str, u32)] = &[
    ("PIN", nrf54l::RESETPIN),
    ("SOFTWARE", nrf54l::SREQ),
    ("WATCHDOG", nrf54l::DOG0 | nrf54l::DOG1),
    (
        "DEBUG",
        nrf54l::DIF | nrf54l::CTRLAPSOFT | nrf54l::CTRLAPHARD | nrf54l::CTRLAPPIN,
    ),
    ("SECURITY", nrf54l::SECTAMPER),
    ("LOWPOWER", nrf54l::OFF | nrf54l::LPCOMP | nrf54l::NFC),
    ("LOCKUP", nrf54l::LOCKUP),
    ("CLOCK", nrf54l::GRTC),
];

/// The nRF54L15 classes for the unclean-boot run. Deliberate: pin reset, the CTRL-AP resets and
/// `DIF` (a debugger's), the System OFF wake sources (`OFF`, `LPCOMP`, `GRTC`, `NFC`), and
/// `SECTAMPER`: the chip's voltage glitch detectors and the reset they trigger are on after every
/// reset, until `embassy_nrf::init` switches the detectors off, so a supply dip early in a boot can
/// show as a tamper reset instead of a brown-out (no bit). Unclean: both watchdogs and `LOCKUP`. `SREQ` carries a panic marker, as on the nRF52 (our own reboots
/// clear the marker first, so a panic source seen after `SREQ` is a panic's), but over the plain
/// Unclean boot marker it is deliberate: a probe's reset. No bit at all is a power-on or brown-out
/// reset, or a glitch detector's: the only three that clear RESETREAS, and they clear
/// `POWER.GPREGRET` with it (datasheet, "Reset behavior"), so [`PanicMark::carried_from`] has the
/// same rule here as on the nRF52840.
pub const NRF54L_CLASSES: ResetClasses = ResetClasses {
    deliberate: nrf54l::RESETPIN
        | nrf54l::CTRLAPSOFT
        | nrf54l::CTRLAPHARD
        | nrf54l::CTRLAPPIN
        | nrf54l::OFF
        | nrf54l::LPCOMP
        | nrf54l::DIF
        | nrf54l::GRTC
        | nrf54l::NFC
        | nrf54l::SECTAMPER,
    unclean: nrf54l::DOG0 | nrf54l::DOG1 | nrf54l::LOCKUP,
    deliberate_over_unclean: nrf54l::SREQ,
};

// One bit for both chips, for [`by_pin`].
const _: () = assert!(RESETPIN == nrf54l::RESETPIN);

/// Whether a press of the reset button started this boot: the raw RESETREAS has the pin's bit. The
/// bits beside it do not matter, because a pin reset can set others falsely (nRF52840 erratum 136,
/// "Bits in RESETREAS are set when they should not be"; Nordic's start-up code clears them on both
/// chips). Every boot clears the register, so the bit is never an earlier reset's. A watchdog or a
/// soft reset does not set it, and a power-on or a brown-out leaves no bit at all.
pub const fn by_pin(reasons: u32) -> bool {
    reasons & RESETPIN != 0
}

/// Longest reset reason text (the labels plus a panic note).
pub const REASON_LEN: usize = 112;

/// The reset reason text for `reasons` (raw RESETREAS of the chip whose `labels` table is given:
/// [`NRF52_LABELS`] or [`NRF54L_LABELS`]) and the panic marker of the previous run.
///
/// `POR` stands for no RESETREAS bit at all, as Zephyr reports it on the nRF52.
pub fn reset_reason_text(
    labels: &[(&str, u32)],
    reasons: u32,
    panic: Option<PanicMark>,
) -> String<REASON_LEN> {
    reset_reason_text_por::<true>(labels, reasons, panic)
}

/// [`reset_reason_text`] with the no-bit case chosen per chip: `POR` (nRF52, where Zephyr reports
/// a power-on reset for it) or `Unknown` (`POR = false`, nRF54L: hwinfo sets POR only under
/// `NRF_RESETINFO` or VBUS, which the chip lacks).
pub fn reset_reason_text_por<const POR: bool>(
    labels: &[(&str, u32)],
    reasons: u32,
    panic: Option<PanicMark>,
) -> String<REASON_LEN> {
    let mut out: String<REASON_LEN> = String::new();
    let mut push = |label: &str| {
        if !out.is_empty() {
            let _ = out.push(' ');
        }
        let _ = out.push_str(label);
    };
    if POR && reasons == 0 {
        push("POR");
    }
    for &(label, mask) in labels {
        if reasons & mask != 0 {
            push(label);
        }
    }
    if out.is_empty() {
        let _ = out.push_str("Unknown");
    }
    if let Some(m) = panic.filter(|m| m.is_panic()) {
        let _ = write!(out, " (panic: {})", m.source.label());
    }
    out
}

#[cfg(all(test, not(target_os = "none")))]
mod tests {
    use super::super::panic_mark::{NRF52_CLASSES, PanicSource};
    use super::*;

    fn text52(reasons: u32, panic: Option<PanicMark>) -> String<REASON_LEN> {
        reset_reason_text(NRF52_LABELS, reasons, panic)
    }

    fn text54(reasons: u32) -> String<REASON_LEN> {
        reset_reason_text_por::<false>(NRF54L_LABELS, reasons, None)
    }

    #[test]
    fn the_pin_bit_is_the_button_whatever_is_beside_it() {
        assert!(by_pin(RESETPIN) && by_pin(nrf54l::RESETPIN) && by_pin(u32::MAX));
        // A power-on or a brown-out.
        assert!(!by_pin(0));
        for bit in 1..32 {
            assert!(!by_pin(1 << bit), "bit {bit}");
            assert!(by_pin(RESETPIN | 1 << bit), "pin and bit {bit}");
        }
        assert!(!by_pin(!RESETPIN));
    }

    #[test]
    fn power_on_has_no_bits() {
        assert_eq!(text52(0, None).as_str(), "POR");
    }

    #[test]
    fn labels_follow_the_zephcore_table_order() {
        assert_eq!(text52(RESETPIN, None).as_str(), "PIN");
        assert_eq!(text52(SREQ | RESETPIN, None).as_str(), "PIN SOFTWARE");
        assert_eq!(text52(DOG, None).as_str(), "WATCHDOG");
        assert_eq!(text52(OFF, None).as_str(), "LOWPOWER");
        assert_eq!(text52(LPCOMP | NFC, None).as_str(), "LOWPOWER");
        assert_eq!(text52(LOCKUP, None).as_str(), "LOCKUP");
        assert_eq!(text52(DIF, None).as_str(), "DEBUG");
    }

    #[test]
    fn unlabelled_bits_are_unknown() {
        assert_eq!(text52(1 << 20, None).as_str(), "Unknown");
    }

    #[test]
    fn panic_note_follows_the_labels() {
        let mark = PanicMark::next(PanicSource::MpslAssert, 0);
        assert_eq!(
            text52(SREQ, Some(mark)).as_str(),
            "SOFTWARE (panic: mpsl assert)"
        );
        assert_eq!(
            text52(0, Some(PanicMark::next(PanicSource::Other, 1))).as_str(),
            "POR (panic: panic)"
        );
    }

    #[test]
    fn an_unclean_marker_adds_no_panic_note() {
        assert_eq!(text52(DOG, Some(PanicMark::boot(1))).as_str(), "WATCHDOG");
    }

    #[test]
    fn nrf54l_bits_follow_the_pac_layout() {
        assert_eq!(text54(0).as_str(), "Unknown");
        assert_eq!(text54(1 << 0).as_str(), "PIN");
        assert_eq!(text54(1 << 1).as_str(), "WATCHDOG");
        assert_eq!(text54(1 << 2).as_str(), "WATCHDOG");
        assert_eq!(text54((1 << 1) | (1 << 2)).as_str(), "WATCHDOG");
        assert_eq!(text54(1 << 6).as_str(), "SOFTWARE");
        assert_eq!(text54(1 << 7).as_str(), "LOCKUP");
        assert_eq!(text54(1 << 10).as_str(), "DEBUG");
        for bit in [3, 4, 5] {
            assert_eq!(text54(1 << bit).as_str(), "DEBUG", "CTRL-AP bit {bit}");
        }
        assert_eq!(text54(1 << 11).as_str(), "CLOCK");
        assert_eq!(text54(1 << 13).as_str(), "SECURITY");
        for bit in [8, 9, 12] {
            assert_eq!(text54(1 << bit).as_str(), "LOWPOWER", "wake bit {bit}");
        }
        assert_eq!(text54(1 << 14).as_str(), "Unknown");
        assert_eq!(text54((1 << 6) | (1 << 0)).as_str(), "PIN SOFTWARE");
    }

    #[test]
    fn the_tables_are_not_interchangeable() {
        // nRF52 SREQ (bit 2) is an nRF54L DOG1 bit and nRF52 OFF (bit 16) is unused there: a table
        // must never be applied to the other chip's register.
        assert_eq!(text52(1 << 2, None).as_str(), "SOFTWARE");
        assert_eq!(text54(1 << 2).as_str(), "WATCHDOG");
        assert_eq!(text54(1 << 16).as_str(), "Unknown");
    }

    #[test]
    fn a_panic_note_follows_the_nrf54l_labels_too() {
        let mark = PanicMark::next(PanicSource::Other, 0);
        assert_eq!(
            reset_reason_text(NRF54L_LABELS, 1 << 6, Some(mark)).as_str(),
            "SOFTWARE (panic: panic)"
        );
    }

    #[test]
    fn an_empty_table_leaves_unknown() {
        assert_eq!(reset_reason_text(&[], 1, None).as_str(), "Unknown");
        assert_eq!(reset_reason_text(&[], 0, None).as_str(), "POR");
    }

    fn carried54(reason: u32, previous: Option<PanicMark>) -> u8 {
        PanicMark::carried_for(NRF54L_CLASSES, reason, previous)
    }

    #[test]
    fn nrf54l_classes_follow_the_pac_layout() {
        let stale = Some(PanicMark::boot(0));
        // Deliberate: pin, every debugger reset, every System OFF wake source, the tamper reset.
        for bit in [0, 3, 4, 5, 8, 9, 10, 11, 12, 13] {
            assert_eq!(carried54(1 << bit, stale), 0, "bit {bit}");
        }
        // SREQ over the plain Unclean boot marker is a probe reset: deliberate.
        assert_eq!(carried54(nrf54l::SREQ, stale), 0);
        // Both watchdogs and the lockup count as one event without a marker.
        for bit in [1, 2, 7] {
            assert_eq!(carried54(1 << bit, None), 1, "bit {bit}");
        }
        assert_eq!(carried54(nrf54l::SREQ, None), 0);
        assert_eq!(carried54(0, None), 0);
        // A wedge plus a pin press is the person: nothing carried.
        assert_eq!(carried54(nrf54l::DOG0 | nrf54l::RESETPIN, stale), 0);
    }

    #[test]
    fn nrf54l_sreq_after_a_panic_still_counts() {
        // record_and_reset writes a panic source before its SREQ: the run continues.
        for source in [
            PanicSource::Fault,
            PanicSource::MpslAssert,
            PanicSource::SdcFault,
            PanicSource::Rng,
            PanicSource::BondErase,
            PanicSource::Other,
        ] {
            let mark = PanicMark::next(source, 1);
            assert_eq!(carried54(nrf54l::SREQ, Some(mark)), 2, "{source:?}");
        }
        // Our own reboot cleared the marker: nothing either way.
        assert_eq!(carried54(nrf54l::SREQ, None), 0);
        // SREQ together with a watchdog bit over an Unclean marker is still a wedge.
        let stale = Some(PanicMark::boot(1));
        assert_eq!(carried54(nrf54l::SREQ | nrf54l::DOG0, stale), 2);
        assert_eq!(carried54(nrf54l::SREQ | nrf54l::LOCKUP, stale), 2);
    }

    #[test]
    fn nrf54l_reflashes_never_open_the_fault_console() {
        // Each boot writes the Unclean marker; a probe then resets (SREQ) before 60 s.
        let mut mark = None;
        for _ in 0..5 {
            let carried = carried54(nrf54l::SREQ, mark);
            assert_eq!(carried, 0);
            mark = Some(PanicMark::boot(carried));
        }
        // The same loop of watchdog resets still reaches the threshold.
        let mut mark = None;
        let mut carried = 0;
        for _ in 0..3 {
            carried = carried54(nrf54l::DOG0, mark);
            mark = Some(PanicMark::boot(carried));
        }
        assert!(carried >= 2);
    }

    #[test]
    fn nrf54l_power_dips_never_open_the_fault_console() {
        // The marker's RAM copy survives each dip. A brown-out sets no bit; one that the glitch
        // detectors catch first is a tamper reset.
        for reason in [0, nrf54l::SECTAMPER] {
            let mut mark = None;
            for dip in 1..=5 {
                let carried = carried54(reason, mark);
                assert_eq!(carried, 0, "reason {reason:#x}, dip {dip}");
                mark = Some(PanicMark::boot(carried));
            }
            // Real failures after the dips still count to the threshold.
            for wedge in [nrf54l::DOG0, nrf54l::DOG1, nrf54l::LOCKUP] {
                let first = carried54(wedge, mark);
                let second = carried54(wedge, Some(PanicMark::boot(first)));
                assert_eq!((first, second), (1, 2), "wedge {wedge:#x}");
            }
        }
    }

    #[test]
    fn with_no_reason_only_a_marker_in_the_register_counts_on_both_chips() {
        for (chip, classes) in [("nRF52840", NRF52_CLASSES), ("nRF54L15", NRF54L_CLASSES)] {
            let carried = |register, ram| PanicMark::carried_from(classes, 0, register, ram);
            assert_eq!(carried(None, None), 0, "{chip}: a first boot");
            for source in [
                PanicSource::Fault,
                PanicSource::MpslAssert,
                PanicSource::SdcFault,
                PanicSource::Rng,
                PanicSource::BondErase,
                PanicSource::Other,
                PanicSource::Unclean,
            ] {
                for consecutive in 1..=3 {
                    let mark = Some(PanicMark {
                        source,
                        consecutive,
                    });
                    // A power loss clears the register, so something else cleared RESETREAS.
                    assert_eq!(carried(mark, mark), consecutive, "{chip}: {mark:?}");
                    assert_eq!(carried(mark, None), consecutive, "{chip}: {mark:?}");
                    // Only the RAM kept it: a short dip.
                    assert_eq!(carried(None, mark), 0, "{chip}: {mark:?}");
                }
            }
            // The two differ: the register's is the one that counts.
            let (one, two) = (Some(PanicMark::boot(0)), Some(PanicMark::boot(1)));
            assert_eq!(carried(one, two), 1, "{chip}");
        }
    }

    #[test]
    fn nrf52_sreq_is_unchanged() {
        // The nRF52 table has no deliberate-over-Unclean bits: SREQ (bit 2) carries as before.
        let stale = Some(PanicMark::boot(0));
        assert_eq!(PanicMark::carried(1 << 2, stale), 1);
    }

    #[test]
    fn nrf52_classes_differ_from_nrf54l() {
        // nRF52 bit 3 is LOCKUP (unclean); nRF54L bit 3 is CTRLAPSOFT (a debugger: deliberate).
        let stale = Some(PanicMark::boot(0));
        assert_eq!(PanicMark::carried(1 << 3, None), 1);
        assert_eq!(carried54(1 << 3, stale), 0);
        // nRF52 bit 16 is OFF (deliberate); nRF54L has nothing there.
        assert_eq!(PanicMark::carried(1 << 16, stale), 0);
        assert_eq!(carried54(1 << 16, stale), 1);
        // nRF54L LOCKUP (bit 7) is unclean; on the nRF52 bit 7 is unused.
        assert_eq!(carried54(1 << 7, None), 1);
        assert_eq!(PanicMark::carried(1 << 7, None), 0);
    }

    #[test]
    fn longest_text_fits() {
        let all = RESETPIN | DOG | SREQ | LOCKUP | OFF | DIF;
        let mark = PanicMark::next(PanicSource::MpslAssert, 0);
        let t = text52(all, Some(mark));
        assert!(t.ends_with("(panic: mpsl assert)"));
        assert!(t.len() < REASON_LEN);
    }
}
