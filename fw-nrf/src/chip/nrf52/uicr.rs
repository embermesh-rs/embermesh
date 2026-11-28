//! UICR `NFCPINS`: make P0.09 and P0.10 GPIOs when a board needs them (the RAK3401's SX1262
//! BUSY and DIO1).
//!
//! The UF2 bootloader and earlier firmware leave the word at the NFC default (or something
//! else); with the pins still on the NFC antenna the radio's BUSY and DIO1 never move. This is
//! the same word `embassy-nrf`'s `nfc-pins-as-gpio` feature writes, but only for the board that
//! asks, so the other boards' UICR stays untouched. Only `PROTECT` goes 1 to 0: no erase, and
//! the write is skipped when it is already 0.

use embassy_nrf::pac;
use embassy_nrf::pac::nvmc::vals::Wen;
use embassy_nrf::pac::uicr::regs::Nfcpins;

use crate::chip::boot;
use crate::pure::uicr::{NfcPins, nfc_gpio_word, nfc_pins};

/// The live `UICR.NFCPINS` word.
pub fn nfcpins_raw() -> u32 {
    pac::UICR.nfcpins().read().0
}

/// How the pins are configured now.
pub fn nfc_pins_now() -> NfcPins {
    nfc_pins(nfcpins_raw())
}

/// Makes P0.09 and P0.10 GPIOs. If the UICR word has to change, programs it through the NVMC
/// and resets the chip (the setting takes effect at reset), so this does not return then.
/// Returns normally when the pins are already GPIOs, or when the write did not take (then the
/// board's radio stays dead rather than anything transmitting).
pub fn ensure_nfc_pins_gpio() {
    let Some(word) = nfc_gpio_word(nfcpins_raw()) else {
        return;
    };
    // Before the executor: nothing else uses the NVMC and no interrupt may run during the write.
    cortex_m::interrupt::free(|_| {
        let nvmc = pac::NVMC;
        nvmc.config().write(|w| w.set_wen(Wen::Wen));
        while !nvmc.ready().read().ready() {}
        pac::UICR.nfcpins().write_value(Nfcpins(word));
        cortex_m::asm::dsb();
        while !nvmc.ready().read().ready() {}
        nvmc.config().write(|w| w.set_wen(Wen::Ren));
        while !nvmc.ready().read().ready() {}
    });
    if nfc_pins_now() == NfcPins::Gpio {
        boot::reboot();
    }
}
