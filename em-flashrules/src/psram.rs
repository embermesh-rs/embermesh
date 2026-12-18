//! The embedded PSRAM an ESP32-S3 reports in its eFuse, and whether that fits the board an image
//! is for.
//!
//! The Heltec WiFi LoRa 32 boards tell themselves apart by the chip: the V3 has an ESP32-S3FN8
//! (no PSRAM), the V4 an ESP32-S3R2 (2 MB quad PSRAM) and the V4-R8 an ESP32-S3R8 (8 MB octal
//! PSRAM, on GPIO33 to GPIO37, where the V4 has other lines). The V4 and V4-R8 share a partition
//! table, so only the chip (and the app descriptor's marker) says which one a node is.
//!
//! The field is `PSRAM_CAP` (eFuse block 1, bits 131 and 132: word 4, bits 3 and 4) with
//! `PSRAM_CAP_3` (block 1, bit 179: word 5, bit 19) as its bit 2. The words and the decoding are
//! esptool 5.7.0's (`esptool/targets/esp32s3.py`: `EFUSE_BLOCK1_ADDR`, `get_psram_cap` and the
//! table of `get_chip_features`), and the firmware's own boot guard decodes them the same way.
//! esptool-js 0.7.1, which the web flasher uses, reads the same word 4 but not the bit of word 5.
//!
//! This module does no I/O: the caller reads the two words (xtask with `esptool read-mem`, the
//! web flasher with the ROM loader's read-register command) and hands them in.

use crate::BoardSpec;

/// The address of eFuse block 1, word 4 of the ESP32-S3 (`EFUSE_RD_MAC_SPI_SYS_4`): holds
/// `PSRAM_CAP` in bits 3 and 4.
pub const ESP32S3_EFUSE_BLOCK1_WORD4: u32 = 0x6000_7054;
/// The address of eFuse block 1, word 5 of the ESP32-S3 (`EFUSE_RD_MAC_SPI_SYS_5`): holds
/// `PSRAM_CAP_3` in bit 19.
pub const ESP32S3_EFUSE_BLOCK1_WORD5: u32 = 0x6000_7058;

/// The PSRAM inside an ESP32-S3's package, as its eFuse says.
///
/// The mode follows the part: Espressif's ESP32-S3 datasheet lists the 2 MB parts as quad SPI
/// and the 8 MB and 16 MB parts as octal SPI.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum EmbeddedPsram {
    /// No embedded PSRAM (value 0), as on the ESP32-S3FN8. A module may still carry an external
    /// one, which the eFuse does not record.
    Absent,
    /// 8 MB, octal (value 1).
    Octal8M,
    /// 2 MB, quad (value 2).
    Quad2M,
    /// 16 MB, octal (value 3).
    Octal16M,
    /// 4 MB (value 4): esptool names the size, not the mode.
    Mb4,
    /// A value esptool does not name (5 to 7).
    Unknown(u8),
}

impl EmbeddedPsram {
    /// Decodes the eFuse block 1 words 4 and 5 (read from [`ESP32S3_EFUSE_BLOCK1_WORD4`] and
    /// [`ESP32S3_EFUSE_BLOCK1_WORD5`]). Every other bit of the words is ignored.
    pub const fn from_efuse(word4: u32, word5: u32) -> EmbeddedPsram {
        let v = ((word4 >> 3) & 0b11) | (((word5 >> 19) & 1) << 2);
        match v {
            0 => EmbeddedPsram::Absent,
            1 => EmbeddedPsram::Octal8M,
            2 => EmbeddedPsram::Quad2M,
            3 => EmbeddedPsram::Octal16M,
            4 => EmbeddedPsram::Mb4,
            // `v` has three bits, so it fits.
            n => EmbeddedPsram::Unknown(n as u8),
        }
    }

    /// Whether the PSRAM is on the octal bus, which takes GPIO33 to GPIO37.
    pub const fn is_octal(self) -> bool {
        matches!(self, EmbeddedPsram::Octal8M | EmbeddedPsram::Octal16M)
    }

    /// Words for messages: `no embedded PSRAM`, `2 MB quad PSRAM`, ...
    pub const fn label(self) -> &'static str {
        match self {
            EmbeddedPsram::Absent => "no embedded PSRAM",
            EmbeddedPsram::Octal8M => "8 MB octal PSRAM",
            EmbeddedPsram::Quad2M => "2 MB quad PSRAM",
            EmbeddedPsram::Octal16M => "16 MB octal PSRAM",
            EmbeddedPsram::Mb4 => "4 MB PSRAM (mode unknown)",
            EmbeddedPsram::Unknown(_) => "an unknown embedded PSRAM",
        }
    }
}

/// The boards whose images are checked against the chip's PSRAM, and the PSRAM each has.
const EXPECTED: &[(&str, EmbeddedPsram)] = &[
    ("heltec-v3", EmbeddedPsram::Absent),
    ("heltec-v4", EmbeddedPsram::Quad2M),
    ("heltec-v4r8", EmbeddedPsram::Octal8M),
];

/// The embedded PSRAM of `board`'s chip, for the boards that are checked (the Heltec WiFi LoRa
/// 32 V3, V4 and V4-R8). `None` for every other board: the XIAO ESP32-S3, the RAK3112 and the
/// T-Deck are not told apart by their PSRAM, and the nRF boards have none to check.
pub fn expected_psram(board: &BoardSpec) -> Option<EmbeddedPsram> {
    EXPECTED
        .iter()
        .find(|(name, _)| *name == board.name)
        .map(|(_, p)| *p)
}

/// The checked board whose chip has `found`, if one has: the board a refused node looks like.
pub fn psram_board(found: EmbeddedPsram) -> Option<&'static str> {
    EXPECTED
        .iter()
        .find(|(_, p)| *p == found)
        .map(|(name, _)| *name)
}

/// What the chip's PSRAM says about flashing (or backing up) `board`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PsramCheck {
    /// The board is not one that is checked; nothing to do.
    NotChecked,
    /// The chip has the board's PSRAM.
    Match,
    /// The eFuse could not be read. Go on with a warning: the image's own boot guard still halts
    /// it on an octal chip it does not belong on.
    Unread {
        /// What the board has.
        expected: EmbeddedPsram,
    },
    /// The chip has other PSRAM than the board: refuse.
    Contradiction {
        /// What the board has.
        expected: EmbeddedPsram,
        /// What the chip reports.
        found: EmbeddedPsram,
        /// The checked board with that PSRAM, if any.
        looks_like: Option<&'static str>,
    },
}

/// Judges the chip's PSRAM `found` (`None`: it could not be read) for `board`. Any difference
/// from the board's PSRAM refuses, not only an octal one: the three Heltec boards differ in their
/// pins, so a chip of another Heltec board is the wrong board.
pub fn esp_psram_check(board: &BoardSpec, found: Option<EmbeddedPsram>) -> PsramCheck {
    let Some(expected) = expected_psram(board) else {
        return PsramCheck::NotChecked;
    };
    match found {
        None => PsramCheck::Unread { expected },
        Some(f) if f == expected => PsramCheck::Match,
        Some(f) => PsramCheck::Contradiction {
            expected,
            found: f,
            looks_like: psram_board(f),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::board;

    /// eFuse words with `PSRAM_CAP` = `cap` and `PSRAM_CAP_3` = `hi`, every other bit set, so
    /// the decoder must mask.
    fn words(cap: u32, hi: bool) -> (u32, u32) {
        let w4 = !(0b11 << 3) | (cap << 3);
        let w5 = if hi { u32::MAX } else { !(1 << 19) };
        (w4, w5)
    }

    #[test]
    fn the_efuse_decodes_as_esptool() {
        let d = |cap, hi| {
            let (a, b) = words(cap, hi);
            EmbeddedPsram::from_efuse(a, b)
        };
        assert_eq!(d(0, false), EmbeddedPsram::Absent);
        assert_eq!(d(1, false), EmbeddedPsram::Octal8M);
        assert_eq!(d(2, false), EmbeddedPsram::Quad2M);
        assert_eq!(d(3, false), EmbeddedPsram::Octal16M);
        assert_eq!(d(0, true), EmbeddedPsram::Mb4);
        assert_eq!(d(1, true), EmbeddedPsram::Unknown(5));
        assert_eq!(d(2, true), EmbeddedPsram::Unknown(6));
        assert_eq!(d(3, true), EmbeddedPsram::Unknown(7));
        // All bits clear, and only the field's bits set.
        assert_eq!(EmbeddedPsram::from_efuse(0, 0), EmbeddedPsram::Absent);
        assert_eq!(EmbeddedPsram::from_efuse(1 << 3, 0), EmbeddedPsram::Octal8M);
        assert_eq!(EmbeddedPsram::from_efuse(2 << 3, 0), EmbeddedPsram::Quad2M);
        assert_eq!(EmbeddedPsram::from_efuse(0, 1 << 19), EmbeddedPsram::Mb4);
        // A real ESP32-S3R8's word 4 (PSRAM vendor AP_1v8 in bits 7 and 8, cap 1).
        assert_eq!(
            EmbeddedPsram::from_efuse(0x0000_0108, 0),
            EmbeddedPsram::Octal8M
        );
        assert_eq!(
            EmbeddedPsram::from_efuse(0x0000_0090, 0),
            EmbeddedPsram::Quad2M
        );
    }

    #[test]
    fn only_the_8_and_16_mb_parts_are_octal() {
        assert!(EmbeddedPsram::Octal8M.is_octal());
        assert!(EmbeddedPsram::Octal16M.is_octal());
        for p in [
            EmbeddedPsram::Absent,
            EmbeddedPsram::Quad2M,
            EmbeddedPsram::Mb4,
            EmbeddedPsram::Unknown(5),
        ] {
            assert!(!p.is_octal(), "{p:?}");
            assert!(!p.label().is_empty());
        }
    }

    #[test]
    fn the_heltec_boards_expect_their_chip_and_no_other_board_is_checked() {
        let e = |n: &str| expected_psram(board(n).unwrap());
        assert_eq!(e("hv3"), Some(EmbeddedPsram::Absent));
        assert_eq!(e("hv4"), Some(EmbeddedPsram::Quad2M));
        assert_eq!(e("hv4r8"), Some(EmbeddedPsram::Octal8M));
        for b in crate::BOARDS {
            if !b.name.starts_with("heltec-v") {
                assert_eq!(expected_psram(b), None, "{}", b.name);
                assert_eq!(esp_psram_check(b, None), PsramCheck::NotChecked);
                assert_eq!(
                    esp_psram_check(b, Some(EmbeddedPsram::Octal8M)),
                    PsramCheck::NotChecked
                );
            }
        }
        // Every name in the table is a board.
        for (name, _) in EXPECTED {
            assert!(board(name).is_some(), "{name}");
        }
    }

    #[test]
    fn each_heltec_board_matches_only_its_own_chip() {
        let all = [
            EmbeddedPsram::Absent,
            EmbeddedPsram::Octal8M,
            EmbeddedPsram::Quad2M,
            EmbeddedPsram::Octal16M,
            EmbeddedPsram::Mb4,
            EmbeddedPsram::Unknown(6),
        ];
        for (name, own) in EXPECTED {
            let b = board(name).unwrap();
            for found in all {
                let c = esp_psram_check(b, Some(found));
                if found == *own {
                    assert_eq!(c, PsramCheck::Match, "{name} {found:?}");
                } else {
                    assert_eq!(
                        c,
                        PsramCheck::Contradiction {
                            expected: *own,
                            found,
                            looks_like: psram_board(found),
                        },
                        "{name} {found:?}"
                    );
                }
            }
            // Missing information only warns.
            assert_eq!(
                esp_psram_check(b, None),
                PsramCheck::Unread { expected: *own }
            );
        }
    }

    #[test]
    fn a_contradiction_names_the_board_the_chip_looks_like() {
        let v4 = board("heltec-v4").unwrap();
        let r8 = board("heltec-v4r8").unwrap();
        let v3 = board("heltec-v3").unwrap();
        let looks = |b, f| match esp_psram_check(b, Some(f)) {
            PsramCheck::Contradiction { looks_like, .. } => looks_like,
            other => panic!("{other:?}"),
        };
        // V4 image, R8 chip; R8 image, V4 chip; either on a V3's chip; V3 image on either.
        assert_eq!(looks(v4, EmbeddedPsram::Octal8M), Some("heltec-v4r8"));
        assert_eq!(looks(r8, EmbeddedPsram::Quad2M), Some("heltec-v4"));
        assert_eq!(looks(v4, EmbeddedPsram::Absent), Some("heltec-v3"));
        assert_eq!(looks(r8, EmbeddedPsram::Absent), Some("heltec-v3"));
        assert_eq!(looks(v3, EmbeddedPsram::Quad2M), Some("heltec-v4"));
        assert_eq!(looks(v3, EmbeddedPsram::Octal8M), Some("heltec-v4r8"));
        // A chip of none of them.
        assert_eq!(looks(v3, EmbeddedPsram::Octal16M), None);
        assert_eq!(looks(r8, EmbeddedPsram::Mb4), None);
    }
}
