//! The UF2 bootloader's version, read from its flash image, and the nRF52 `start ota` choice that
//! depends on it.
//!
//! The Adafruit-derived UF2 bootloader keeps its `INFO_UF2.TXT` text (`UF2 Bootloader <version> ...`)
//! in flash. ZephCore scans for it (`ZephyrBoard::getBootloaderVersion`) so that `get bootloader.ver`
//! can answer, and so that `start ota` can tell the GDFU bootloader (version `gdfu-...`) from the
//! stock BLE DFU one (`CommonCLI.cpp`). [`gdfu_bootloader`] tells the two GDFU bootloaders apart for
//! `start gdfu.proxy`. The functions here are pure: the firmware passes in the flash bytes.

use crate::cli::OtaStart;

/// Where the flash window ZephCore scans starts (`0xFB000`).
pub const UF2_INFO_START: usize = 0x000F_B000;
/// Length of the scan window: a marker must start before `UF2_INFO_SCAN_LEN - 15`.
pub const UF2_INFO_SCAN_LEN: usize = 0x3000;
/// The longest version token: ZephCore's buffer holds 32 bytes, so 31 plus the NUL.
pub const VERSION_MAX: usize = 31;
/// Bytes a caller must provide: the scan window plus the longest token that starts at its end.
pub const UF2_INFO_READ_LEN: usize = UF2_INFO_SCAN_LEN + VERSION_MAX;
/// A bootloader version with this prefix is the GDFU bootloader.
pub const GDFU_PREFIX: &str = "gdfu-";

/// The text before the version in the bootloader's info string.
const MARKER: &[u8] = b"UF2 Bootloader ";

/// The version token after the first `UF2 Bootloader ` that starts at an offset below
/// `UF2_INFO_SCAN_LEN - 15`.
///
/// The token ends at NUL, space, CR, LF, any byte outside `0x21..=0x7E`, [`VERSION_MAX`] bytes, or
/// the end of `region`. ZephCore stops only at NUL, space, CR and LF; stopping at other bytes too
/// keeps the token a valid `&str` (a real version is plain ASCII, so the result is the same; see
/// `docs/differences.md`). `None` if there is no marker or the token is empty. Bytes beyond
/// `UF2_INFO_READ_LEN` are never looked at.
pub fn uf2_version(region: &[u8]) -> Option<&str> {
    let region = &region[..region.len().min(UF2_INFO_READ_LEN)];
    let last_start = (UF2_INFO_SCAN_LEN - MARKER.len()).min(region.len());
    let at = (0..last_start).find(|&i| region[i..].starts_with(MARKER))?;
    let tail = &region[at + MARKER.len()..];
    let len = tail
        .iter()
        .take(VERSION_MAX)
        .take_while(|b| matches!(**b, 0x21..=0x7E))
        .count();
    if len == 0 {
        return None;
    }
    // The bytes are printable ASCII, so this cannot fail.
    core::str::from_utf8(&tail[..len]).ok()
}

/// `start ota` on an nRF52: the GDFU reply (with `target_id`, FICR `DEVICEADDR[0]`) when the
/// bootloader version starts with `gdfu-`, else the BLE DFU reply. The reset is the same for both.
pub fn nrf52_ota_start(bootloader_version: Option<&str>, target_id: u32) -> OtaStart {
    match bootloader_version {
        Some(v) if v.starts_with(GDFU_PREFIX) => OtaStart::RebootToGdfu { target_id },
        _ => OtaStart::RebootToDfu,
    }
}

/// Where the bootloader's flash starts on the nRF52840.
pub const BOOTLOADER_START: usize = 0x000F_4000;
/// Length of the bootloader's flash.
pub const BOOTLOADER_LEN: usize = 0xC000;

/// Text that only the GDFU target bootloader holds: the marker of its radio band.
const GDFU_TARGET_MARKER: &[u8] = b"GDFU-RF:";
/// Text that the GDFU Companion Bootloader holds: the start of the Companion Bootloader's Bluetooth
/// name.
const GDFU_PROXY_MARKER: &[u8] = b"GDFU 0x";

/// Which GDFU bootloader is installed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum GdfuBootloader {
    /// None, or this chip has no such bootloader.
    #[default]
    None,
    /// The target bootloader: it takes an update over LoRa (`start ota`).
    Target,
    /// The Companion Bootloader: it passes an update from a phone on to a target
    /// (`start gdfu.proxy`).
    Proxy,
}

/// Looks for the GDFU markers in the bootloader's flash (`ZephyrBoard::gdfuBootloader`). The
/// target's marker decides wherever both are present.
pub fn gdfu_bootloader(region: &[u8]) -> GdfuBootloader {
    let has = |marker: &[u8]| region.windows(marker.len()).any(|w| w == marker);
    if has(GDFU_TARGET_MARKER) {
        GdfuBootloader::Target
    } else if has(GDFU_PROXY_MARKER) {
        GdfuBootloader::Proxy
    } else {
        GdfuBootloader::None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    extern crate std;
    use std::vec;
    use std::vec::Vec;

    /// `UF2_INFO_READ_LEN` bytes of erased flash with `text` written at `at`.
    fn flash_with(at: usize, text: &[u8]) -> Vec<u8> {
        let mut v = vec![0xFF; UF2_INFO_READ_LEN];
        v[at..at + text.len()].copy_from_slice(text);
        v
    }

    fn info(version: &str) -> Vec<u8> {
        let mut t = b"UF2 Bootloader ".to_vec();
        t.extend_from_slice(version.as_bytes());
        t
    }

    #[test]
    fn real_info_lines() {
        // The INFO_UF2.TXT lines of an OTAFIX and a stock bootloader.
        let otafix =
            b"UF2 Bootloader 0.9.2-OTAFIX2.3-BP1.4 lib/nrfx (v2.0.0) lib/tinyusb\nModel: x\n";
        let stock = b"UF2 Bootloader 0.6.1 lib/nrfx (v2.0.0)\nModel: x\n";
        assert_eq!(
            uf2_version(&flash_with(0x100, otafix)),
            Some("0.9.2-OTAFIX2.3-BP1.4")
        );
        assert_eq!(uf2_version(&flash_with(0x100, stock)), Some("0.6.1"));
    }

    #[test]
    fn ghostfat_info_text_at_real_offsets() {
        // The bootloader's INFO_UF2.TXT text, as it sits in flash on a real board.
        let gdfu = b"UF2 Bootloader gdfu-2026.12.3 lib/nrfx (v2.0.0) lib/tinyusb (0.10.1-293-gaf8e5a90)\nModel: x\nBoard-ID: x\n";
        let otafix = b"UF2 Bootloader 0.9.2-OTAFIX2.3-BP1.4 lib/nrfx (v2.0.0) lib/tinyusb (0.10.1-293-gaf8e5a90)\nModel: x\n";
        // 0xFC209 and 0xFC16F, as offsets from UF2_INFO_START (0xFB000).
        assert_eq!(
            uf2_version(&flash_with(0x1209, gdfu)),
            Some("gdfu-2026.12.3")
        );
        assert_eq!(
            uf2_version(&flash_with(0x116F, otafix)),
            Some("0.9.2-OTAFIX2.3-BP1.4")
        );
    }

    #[test]
    fn gdfu_token() {
        assert_eq!(
            uf2_version(&flash_with(0x2000, &info("gdfu-1.0.0 lib/x"))),
            Some("gdfu-1.0.0")
        );
    }

    #[test]
    fn marker_offset_bounds() {
        let last = UF2_INFO_SCAN_LEN - 16;
        assert_eq!(uf2_version(&flash_with(0, &info("1.0"))), Some("1.0"));
        assert_eq!(uf2_version(&flash_with(last, &info("1.0"))), Some("1.0"));
        // One byte later is outside the scan window (ZephCore: i < 0x3000 - 15).
        assert_eq!(uf2_version(&flash_with(last + 1, &info("1.0"))), None);
        assert_eq!(
            uf2_version(&flash_with(UF2_INFO_SCAN_LEN, &info("1.0"))),
            None
        );
    }

    #[test]
    fn token_length_limit() {
        let long = "a".repeat(40);
        let v = flash_with(0, &info(&long));
        assert_eq!(uf2_version(&v), Some(&long[..VERSION_MAX]));
        let exact = "b".repeat(VERSION_MAX);
        assert_eq!(
            uf2_version(&flash_with(0, &info(&exact))),
            Some(exact.as_str())
        );
    }

    #[test]
    fn token_ends_at_slice_end() {
        let mut t = info("0.9.2");
        assert_eq!(uf2_version(&t), Some("0.9.2"));
        t.truncate(15 + 3);
        assert_eq!(uf2_version(&t), Some("0.9"));
        // The marker alone: empty token.
        assert_eq!(uf2_version(MARKER), None);
        assert_eq!(uf2_version(&[]), None);
        assert_eq!(uf2_version(b"UF2 Bootloader"), None);
    }

    #[test]
    fn terminators() {
        for term in [0x00u8, b' ', b'\r', b'\n', 0x80, 0xFF, 0x1F, 0x7F] {
            let mut t = info("1.2");
            t.push(term);
            t.extend_from_slice(b"junk");
            assert_eq!(uf2_version(&flash_with(0, &t)), Some("1.2"), "{term:#x}");
        }
    }

    #[test]
    fn empty_token_is_none() {
        for term in [0x00u8, b' ', b'\r', b'\n', 0xFF] {
            let mut t = b"UF2 Bootloader ".to_vec();
            t.push(term);
            t.extend_from_slice(b"abc");
            assert_eq!(uf2_version(&flash_with(0, &t)), None, "{term:#x}");
        }
    }

    #[test]
    fn first_marker_wins() {
        let mut v = flash_with(0x10, &info("first"));
        let b = info("second");
        v[0x400..0x400 + b.len()].copy_from_slice(&b);
        assert_eq!(uf2_version(&v), Some("first"));
        // An empty first token does not fall through to the second marker (ZephCore returns
        // `len > 0` for the first one it finds).
        let mut v = flash_with(0x10, b"UF2 Bootloader  x");
        v[0x400..0x400 + b.len()].copy_from_slice(&b);
        assert_eq!(uf2_version(&v), None);
    }

    #[test]
    fn erased_or_garbage_region_is_none() {
        assert_eq!(uf2_version(&vec![0xFF; UF2_INFO_READ_LEN]), None);
        assert_eq!(uf2_version(&vec![0x00; UF2_INFO_READ_LEN]), None);
        // A partial marker.
        assert_eq!(uf2_version(&flash_with(0, b"UF2 Bootloade")), None);
    }

    #[test]
    fn oversized_slice_is_clamped() {
        // A marker past the window in a longer slice is still ignored.
        let mut v = vec![0xFF; UF2_INFO_READ_LEN + 64];
        let t = info("late");
        v[UF2_INFO_READ_LEN..UF2_INFO_READ_LEN + t.len().min(64)]
            .copy_from_slice(&t[..t.len().min(64)]);
        assert_eq!(uf2_version(&v), None);
    }

    #[test]
    fn gdfu_markers_anywhere_in_the_bootloader() {
        let with = |parts: &[(usize, &[u8])]| {
            let mut v = vec![0xFF; BOOTLOADER_LEN];
            for (at, text) in parts {
                v[*at..at + text.len()].copy_from_slice(text);
            }
            gdfu_bootloader(&v)
        };
        let (t, p) = (GDFU_TARGET_MARKER, GDFU_PROXY_MARKER);
        assert_eq!(with(&[]), GdfuBootloader::None);
        // At both ends of the region, and in the middle.
        for at in [0, 1, 0x5555, BOOTLOADER_LEN - t.len()] {
            assert_eq!(with(&[(at, t)]), GdfuBootloader::Target, "{at:#x}");
        }
        for at in [0, 1, 0x5555, BOOTLOADER_LEN - p.len()] {
            assert_eq!(with(&[(at, p)]), GdfuBootloader::Proxy, "{at:#x}");
        }
        // The target's marker decides, whichever comes first.
        assert_eq!(with(&[(0, p), (100, t)]), GdfuBootloader::Target);
        assert_eq!(with(&[(0, t), (100, p)]), GdfuBootloader::Target);
        // A marker cut off by the end, or in other letters, is none.
        assert_eq!(with(&[(BOOTLOADER_LEN - 6, &p[..6])]), GdfuBootloader::None);
        assert_eq!(
            with(&[(0, b"gdfu 0x GDFU-rf: GDFU_0x")]),
            GdfuBootloader::None
        );
        for short in [&b""[..], b"G", b"GDFU 0"] {
            assert_eq!(gdfu_bootloader(short), GdfuBootloader::None);
        }
    }

    #[test]
    fn ota_start_choice() {
        let gdfu = OtaStart::RebootToGdfu { target_id: 7 };
        for (v, want) in [
            (None, OtaStart::RebootToDfu),
            (Some("0.9.2"), OtaStart::RebootToDfu),
            (Some(""), OtaStart::RebootToDfu),
            (Some("gdf"), OtaStart::RebootToDfu),
            (Some("GDFU-1"), OtaStart::RebootToDfu),
            (Some("xgdfu-1"), OtaStart::RebootToDfu),
            (Some("gdfu-"), gdfu.clone()),
            (Some("gdfu-1"), gdfu.clone()),
            (Some("gdfu-1.0.0"), gdfu),
        ] {
            assert_eq!(nrf52_ota_start(v, 7), want, "{v:?}");
        }
    }
}
