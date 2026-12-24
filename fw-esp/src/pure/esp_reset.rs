//! ESP32-S3 reset reasons: how they count for the unclean-boot run and how they read in the reset
//! reason text. Pure.
//!
//! The chip reports one `SocResetReason` code per reset (the ROM's `rtc_get_reset_reason`); the
//! firmware turns it into the bit `1 << code` so the shared [`ResetClasses`] and
//! [`reset_reason_text_por`](super::reset::reset_reason_text_por) work on it as on the nRF chips'
//! RESETREAS bits. Every code is below 32.

use super::panic_mark::ResetClasses;

/// `SocResetReason` codes of the ESP32-S3 (ESP-IDF `soc/reset_reasons.h`).
pub mod code {
    /// Power-on (also brown-out and super watchdog in ESP-IDF's reading; the EN pin too).
    pub const POWERON: u32 = 0x01;
    /// Software reset of the digital core (`esp_hal::system::software_reset`).
    pub const CORE_SW: u32 = 0x03;
    /// Wake from deep sleep.
    pub const DEEPSLEEP: u32 = 0x05;
    /// Main watchdog 0 (TIMG0) reset of the digital core.
    pub const CORE_MWDT0: u32 = 0x07;
    /// Main watchdog 1 (TIMG1) reset of the digital core.
    pub const CORE_MWDT1: u32 = 0x08;
    /// RTC watchdog reset of the digital core.
    pub const CORE_RTC_WDT: u32 = 0x09;
    /// Main watchdog 0 reset of the CPU.
    pub const CPU_MWDT0: u32 = 0x0B;
    /// Software reset of the CPU.
    pub const CPU_SW: u32 = 0x0C;
    /// RTC watchdog reset of the CPU.
    pub const CPU_RTC_WDT: u32 = 0x0D;
    /// Brown-out of the digital core supply.
    pub const SYS_BROWNOUT: u32 = 0x0F;
    /// RTC watchdog reset of the digital core and the RTC.
    pub const SYS_RTC_WDT: u32 = 0x10;
    /// Main watchdog 1 reset of the CPU.
    pub const CPU_MWDT1: u32 = 0x11;
    /// Super watchdog reset of the digital core and the RTC.
    pub const SUPER_WDT: u32 = 0x12;
    /// Reset requested over the USB-Serial-JTAG's serial side (a host tool's DTR/RTS).
    pub const USB_UART: u32 = 0x15;
    /// Reset requested over the USB-Serial-JTAG's JTAG side.
    pub const USB_JTAG: u32 = 0x16;
    /// Reset of the CPU by JTAG.
    pub const JTAG_CPU: u32 = 0x18;
}

/// The bit of reset code `c`.
const fn bit(c: u32) -> u32 {
    1 << c
}

/// The bit of `code` in the firmware's reset mask (`ResetInfo::reason`); 0 for a code that does
/// not fit (none on this chip does not).
pub const fn reason_bit(code: u32) -> u32 {
    if code < 32 { 1 << code } else { 0 }
}

/// How the ESP32-S3 reset codes count for the unclean-boot run. Deliberate: power-on, brown-out
/// (the marker in the RTC memory can survive it, and a supply dip is not a failed boot), deep-sleep
/// wake, and the resets a host tool asks for over USB (serial or JTAG side) or JTAG. Unclean: every
/// watchdog. A software reset carries the marker the previous run left: our own reboots clear it,
/// a panic writes its source.
pub const ESP32S3_CLASSES: ResetClasses = ResetClasses {
    deliberate: bit(code::POWERON)
        | bit(code::SYS_BROWNOUT)
        | bit(code::DEEPSLEEP)
        | bit(code::USB_UART)
        | bit(code::USB_JTAG)
        | bit(code::JTAG_CPU),
    unclean: bit(code::CORE_MWDT0)
        | bit(code::CORE_MWDT1)
        | bit(code::CORE_RTC_WDT)
        | bit(code::SYS_RTC_WDT)
        | bit(code::CPU_MWDT0)
        | bit(code::CPU_MWDT1)
        | bit(code::CPU_RTC_WDT)
        | bit(code::SUPER_WDT),
    deliberate_over_unclean: 0,
};

/// The reset labels as ZephCore prints them on an ESP32 (Zephyr's `hwinfo_esp32.c` maps ESP-IDF's
/// reset reasons to the `RESET_*` flags), in the order of ZephCore's label table. Codes with no
/// flag there (USB, JTAG, eFuse, glitches) have no label, so they read `Unknown`.
pub const ESP32S3_LABELS: &[(&str, u32)] = &[
    ("SOFTWARE", bit(code::CORE_SW) | bit(code::CPU_SW)),
    ("BROWNOUT", bit(code::SYS_BROWNOUT)),
    ("POR", bit(code::POWERON)),
    (
        "WATCHDOG",
        bit(code::CORE_MWDT0)
            | bit(code::CORE_MWDT1)
            | bit(code::CORE_RTC_WDT)
            | bit(code::SYS_RTC_WDT)
            | bit(code::CPU_MWDT0)
            | bit(code::CPU_MWDT1)
            | bit(code::CPU_RTC_WDT)
            | bit(code::SUPER_WDT),
    ),
    ("LOWPOWER", bit(code::DEEPSLEEP)),
];

/// Whether a panic message (its first bytes) is one of the CPU exception reports that the
/// runtime turns into a panic: esp-hal's exception and breakpoint handlers (stack-guard writes
/// included) and xtensa-lx-rt's default exception, double exception, coprocessor and interrupt
/// handlers. Such a panic is recorded as a fault, as a HardFault is on the nRF chips. Leading
/// newlines are skipped (esp-hal starts its reports with two).
pub fn is_cpu_exception(message: &[u8]) -> bool {
    const PREFIXES: &[&[u8]] = &[
        b"Exception occurred on ",
        b"Exception: ",
        b"Double Exception: ",
        b"Breakpoint on ",
        b"Detected a write to the stack guard",
        b"Access to the floating point coprocessor",
        b"Interrupt: ",
    ];
    let start = message
        .iter()
        .position(|&b| b != b'\n')
        .unwrap_or(message.len());
    let message = &message[start..];
    PREFIXES.iter().any(|p| message.starts_with(p))
}

#[cfg(all(test, not(target_os = "none")))]
mod tests {
    use super::super::panic_mark::{PanicMark, PanicSource};
    use super::super::reset::reset_reason_text_por;
    use super::*;

    fn text(
        c: u32,
        panic: Option<PanicMark>,
    ) -> heapless::String<{ super::super::reset::REASON_LEN }> {
        reset_reason_text_por::<false>(ESP32S3_LABELS, reason_bit(c), panic)
    }

    #[test]
    fn labels_follow_zephcore() {
        assert_eq!(text(code::POWERON, None).as_str(), "POR");
        assert_eq!(text(code::CORE_SW, None).as_str(), "SOFTWARE");
        assert_eq!(text(code::CPU_SW, None).as_str(), "SOFTWARE");
        assert_eq!(text(code::CORE_MWDT1, None).as_str(), "WATCHDOG");
        assert_eq!(text(code::SUPER_WDT, None).as_str(), "WATCHDOG");
        assert_eq!(text(code::DEEPSLEEP, None).as_str(), "LOWPOWER");
        assert_eq!(text(code::SYS_BROWNOUT, None).as_str(), "BROWNOUT");
        assert_eq!(text(code::USB_UART, None).as_str(), "Unknown");
        assert_eq!(text(code::JTAG_CPU, None).as_str(), "Unknown");
    }

    #[test]
    fn no_code_is_unknown() {
        let t = reset_reason_text_por::<false>(ESP32S3_LABELS, 0, None);
        assert_eq!(t.as_str(), "Unknown");
    }

    #[test]
    fn panic_is_appended() {
        let m = PanicMark::next(PanicSource::Rng, 0);
        assert_eq!(
            text(code::CORE_SW, Some(m)).as_str(),
            "SOFTWARE (panic: rng fault)"
        );
    }

    #[test]
    fn reason_bit_bounds() {
        assert_eq!(reason_bit(0), 1);
        assert_eq!(reason_bit(31), 1 << 31);
        assert_eq!(reason_bit(32), 0);
        assert_eq!(reason_bit(u32::MAX), 0);
    }

    #[test]
    fn classes_are_disjoint() {
        assert_eq!(ESP32S3_CLASSES.deliberate & ESP32S3_CLASSES.unclean, 0);
    }

    #[test]
    fn deliberate_resets_clear_the_run() {
        let prev = Some(PanicMark::next(PanicSource::Other, 1));
        for c in [
            code::POWERON,
            code::SYS_BROWNOUT,
            code::DEEPSLEEP,
            code::USB_UART,
            code::USB_JTAG,
            code::JTAG_CPU,
        ] {
            assert_eq!(
                PanicMark::carried_for(ESP32S3_CLASSES, reason_bit(c), prev),
                0,
                "code {c:#x}"
            );
        }
    }

    #[test]
    fn watchdog_without_marker_counts_one() {
        for c in [
            code::CORE_MWDT0,
            code::CORE_MWDT1,
            code::CORE_RTC_WDT,
            code::SYS_RTC_WDT,
            code::CPU_MWDT0,
            code::CPU_MWDT1,
            code::CPU_RTC_WDT,
            code::SUPER_WDT,
        ] {
            assert_eq!(
                PanicMark::carried_for(ESP32S3_CLASSES, reason_bit(c), None),
                1
            );
        }
    }

    #[test]
    fn software_reset_carries_the_marker() {
        let prev = Some(PanicMark::next(PanicSource::Other, 1));
        assert_eq!(
            PanicMark::carried_for(ESP32S3_CLASSES, reason_bit(code::CORE_SW), prev),
            2
        );
        // Our own reboots clear the marker first: nothing carried.
        assert_eq!(
            PanicMark::carried_for(ESP32S3_CLASSES, reason_bit(code::CORE_SW), None),
            0
        );
    }

    #[test]
    fn cpu_exception_reports_are_recognised() {
        for m in [
            &b"\n\nException occurred on ProCpu 'LoadProhibited'"[..],
            b"\n\nBreakpoint on ProCpu",
            b"\n\nDetected a write to the stack guard value on ProCpu",
            b"Exception: IllegalInstruction, Context",
            b"Double Exception: x",
            b"Access to the floating point coprocessor is not allowed.",
            b"Interrupt: 7, Context",
        ] {
            assert!(is_cpu_exception(m), "{:?}", core::str::from_utf8(m));
        }
    }

    #[test]
    fn other_panics_are_not_exceptions() {
        for m in [
            &b""[..],
            b"\n\n",
            b"index out of bounds",
            b"entropy source lost",
            b"bond erase failed",
            b"Exceptional",
            b"  Exception occurred on ProCpu",
        ] {
            assert!(!is_cpu_exception(m), "{:?}", core::str::from_utf8(m));
        }
    }
}
