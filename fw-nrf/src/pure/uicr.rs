//! UICR `NFCPINS`: whether P0.09 / P0.10 are GPIOs, and the word that makes them so.
//!
//! `NFCPINS` is at 0x1000120C; bit 0 (`PROTECT`) is 1 for NFC antenna pins (the erased value
//! 0xFFFFFFFF) and 0 for GPIO. Flash can only clear bits without an erase, so the change is a
//! plain write of the word with bit 0 cleared; no other bit is touched.

/// `PROTECT`: 1 = pins P0.09/P0.10 are the NFC antenna, 0 = GPIO.
const PROTECT_BIT: u32 = 1;

/// How P0.09 and P0.10 are configured.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NfcPins {
    /// Plain GPIOs.
    Gpio,
    /// NFC antenna inputs (GPIO use is blocked).
    Nfc,
}

/// The pin function selected by the raw `NFCPINS` word.
pub const fn nfc_pins(raw: u32) -> NfcPins {
    if raw & PROTECT_BIT == 0 {
        NfcPins::Gpio
    } else {
        NfcPins::Nfc
    }
}

/// The word to program to make the pins GPIOs, or `None` if they already are. Only clears bits,
/// so it can be written without erasing the UICR page.
pub const fn nfc_gpio_word(raw: u32) -> Option<u32> {
    match nfc_pins(raw) {
        NfcPins::Gpio => None,
        NfcPins::Nfc => Some(raw & !PROTECT_BIT),
    }
}

#[cfg(all(test, not(target_os = "none")))]
mod tests {
    use super::*;

    #[test]
    fn erased_word_is_nfc() {
        assert_eq!(nfc_pins(0xFFFF_FFFF), NfcPins::Nfc);
        assert_eq!(nfc_gpio_word(0xFFFF_FFFF), Some(0xFFFF_FFFE));
    }

    #[test]
    fn gpio_words_need_no_write() {
        assert_eq!(nfc_pins(0), NfcPins::Gpio);
        assert_eq!(nfc_gpio_word(0), None);
        assert_eq!(nfc_gpio_word(0xFFFF_FFFE), None);
    }

    #[test]
    fn write_only_clears_bits() {
        for raw in [0xFFFF_FFFF_u32, 1, 3, 0x1234_5679, 0x8000_0001] {
            let w = nfc_gpio_word(raw).expect("bit 0 set");
            assert_eq!(w & raw, w, "no bit may go 0 to 1");
            assert_eq!(w, raw & !1);
        }
    }
}
