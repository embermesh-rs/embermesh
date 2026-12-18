//! The embedded PSRAM guard: reads the PSRAM the chip reports in its eFuse and, on a board with
//! the guard, refuses to go on when this image would drive that chip's PSRAM bus.
//!
//! Source of the field: esp-hal's ESP32-S3 eFuse table (`efuse::PSRAM_CAP`, block 1 bits 131
//! and 132; `efuse::PSRAM_CAP_3`, block 1 bit 179), which is ESP-IDF's `esp_efuse_table.csv`
//! for the ESP32-S3; the values are decoded as esptool's `esp32s3.py` (`get_psram_cap` and the
//! chip description table) does. See [`crate::pure::board_hw::decode_psram_cap`].
//!
//! The Heltec V4 and V4-R8 share a flash layout but not a pin map: on the V4-R8's ESP32-S3R8,
//! GPIO33 to GPIO37 are the octal PSRAM bus, where the V4 has its LED, its Vext switch and its
//! battery-divider switch. [`check`] runs in `early_init` right after the HAL init, before the
//! board module takes a pin, so a wrong image stops before it drives anything.

use esp_hal::efuse::{PSRAM_CAP, PSRAM_CAP_3, read_field_le};

use crate::pure::board_hw::{
    EmbeddedPsram, PsramKind, PsramVerdict, decode_psram_cap, psram_verdict,
};

/// How often the halt repeats its message, milliseconds.
const HALT_REPEAT_MS: u32 = 5_000;

/// The chip's embedded PSRAM, from its eFuse.
pub fn embedded_psram() -> EmbeddedPsram {
    let cap = read_field_le::<u8>(PSRAM_CAP);
    let cap_3 = read_field_le::<u8>(PSRAM_CAP_3) != 0;
    decode_psram_cap(cap, cap_3)
}

/// Reads the eFuse and halts when an image for a board with `board` PSRAM (named `name`) must
/// not run on this chip ([`PsramVerdict::Halt`]). Returns the reading and the verdict for the
/// boot log. Call before any board pin is taken, on the boards with the guard
/// (`BoardSpec::efuse_guard`).
pub fn check(board: PsramKind, name: &str) -> (EmbeddedPsram, PsramVerdict) {
    let chip = embedded_psram();
    let verdict = psram_verdict(board, chip);
    if verdict == PsramVerdict::Halt {
        halt_wrong_chip(board, name, chip);
    }
    (chip, verdict)
}

/// The TX FIFO holds 128 bytes; wait while it is at least this full.
const UART0_TXFIFO_FULL: u16 = 120;

/// Writes `bytes` to UART0, blocking while its FIFO is nearly full. No pin is taken and the
/// driver is not set up: the ROM leaves UART0 at 115200 baud on GPIO43 (TX), the pad the V3's
/// CP2102 listens to.
fn uart0_write(bytes: &[u8]) {
    let uart = esp_hal::peripherals::UART0::regs();
    for &b in bytes {
        while uart.status().read().txfifo_cnt().bits() >= UART0_TXFIFO_FULL {}
        // SAFETY: the field is the whole 8-bit FIFO data byte, so any `u8` is a valid value; the
        // PAC marks `bits` unsafe for every field.
        #[allow(unsafe_code)]
        uart.fifo().write(|w| unsafe { w.rxfifo_rd_byte().bits(b) });
    }
}

/// A `fmt::Write` over [`uart0_write`].
struct Uart0;

impl core::fmt::Write for Uart0 {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        uart0_write(s.as_bytes());
        Ok(())
    }
}

/// Stops for good without taking a pin: the logger and the wired link are not up yet, so the
/// reason goes straight to the USB-Serial-JTAG and to UART0 (where a USB-to-UART bridge such as
/// the Heltec V3's CP2102 listens) every few seconds. UART0 is written as the ROM left it (115200
/// baud, GPIO43 as TX). The guard runs only on the Heltec boards, and none of them drives GPIO43
/// or GPIO44 before this point (the V3's UART0 link comes up later); on the V4 and V4-R8, whose
/// connector is the chip's own USB, the writes go to a pad nothing listens on, so every guarded
/// board gets both. Only a reflash with the right image gets past this.
fn halt_wrong_chip(board: PsramKind, name: &str, chip: EmbeddedPsram) -> ! {
    let delay = esp_hal::delay::Delay::new();
    loop {
        let _ = core::fmt::Write::write_fmt(
            &mut Uart0,
            format_args!(
                "embermesh: halted: this image is for the {} ({:?} PSRAM), but the chip reports \
                 {} embedded PSRAM. Flash the image for this board.\r\n",
                name,
                board,
                chip.label()
            ),
        );
        esp_println::println!(
            "embermesh: halted: this image is for the {} ({:?} PSRAM), but the chip reports {} \
             embedded PSRAM. Flash the image for this board.",
            name,
            board,
            chip.label()
        );
        delay.delay_millis(HALT_REPEAT_MS);
    }
}
