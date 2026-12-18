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

/// Stops for good without taking a pin: the logger and the wired link are not up yet, so the
/// reason goes straight to the USB-Serial-JTAG every few seconds (seen on the boards whose USB
/// connector is the chip's own; a board behind a USB-to-UART bridge shows nothing). Only a
/// reflash with the right image gets past this.
fn halt_wrong_chip(board: PsramKind, name: &str, chip: EmbeddedPsram) -> ! {
    let delay = esp_hal::delay::Delay::new();
    loop {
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
