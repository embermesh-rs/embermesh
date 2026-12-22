//! `gdfu-pack`: repackages a GDFU bootloader updater (`update-*_nosd.uf2`) as a legacy DFU
//! bootloader package.
//!
//! GDFU is a fork of the OTAFIX bootloader, so the updater and the package are the ones of
//! [`crate::otafix`], with one difference in what the image says about itself. There is no
//! `s140 x.y.z` string. There is a radio marker, `GDFU-RF:b<board>:p<profile>`, that names the
//! GDFU board and the band its radio is built for. The image must carry exactly the expected
//! marker and no other: a build for another board drives the wrong pins, and one for another
//! band transmits where it must not.
//!
//! The SoftDevice is checked against the board's own, and its firmware id is the package's
//! `sd_req`.

use std::path::Path;

use crate::dfu_pkg::{self, Kind};
use crate::otafix::{self, checked_image, require_field, write_package};
use crate::{Error, Result};

/// What every radio marker starts with.
const MARKER: &[u8] = b"GDFU-RF:";

/// A radio band GDFU is built for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Band {
    /// 433 MHz.
    B433,
    /// 868 MHz.
    B868,
    /// 915 MHz.
    B915,
}

impl Band {
    /// The band of `433`, `868` or `915`.
    pub fn parse(s: &str) -> Option<Band> {
        match s {
            "433" => Some(Band::B433),
            "868" => Some(Band::B868),
            "915" => Some(Band::B915),
            _ => None,
        }
    }

    /// The radio profile number in the marker.
    const fn profile(self) -> u8 {
        match self {
            Band::B433 => 1,
            Band::B868 => 2,
            Band::B915 => 3,
        }
    }
}

/// What the caller expects the updater to be.
#[derive(Debug)]
pub struct Expect<'a> {
    /// The board, version, Board-ID and SoftDevice.
    pub bootloader: otafix::Expect<'a>,
    /// The GDFU board number.
    pub gdfu_board: u8,
    /// The radio band.
    pub band: Band,
}

/// Builds the DFU package of the updater `uf2`, member names `<stem>.*`.
///
/// # Errors
///
/// Any check [`otafix::pack`] also makes (board, SoftDevice, names, UF2 layout, Board-ID and
/// version), a version that is not a `gdfu-` one, or a radio marker that is missing, another
/// one, or not the only one.
pub fn pack(uf2: &[u8], expect: &Expect<'_>, stem: &str) -> Result<Vec<u8>> {
    let version = expect.bootloader.version;
    if !version.starts_with("gdfu-") {
        return Err(Error::from(format!("`{version}` is not a GDFU version")));
    }
    let (sd, image) = checked_image(uf2, &expect.bootloader, stem)?;
    let marker = format!("GDFU-RF:b{}:p{}", expect.gdfu_board, expect.band.profile());
    require_field(&image, &marker, b"\0")?;
    let markers = image.windows(MARKER.len()).filter(|w| *w == MARKER).count();
    if markers != 1 {
        return Err(Error::from(format!(
            "updater UF2: the bootloader image has {markers} radio markers, not only `{marker}`"
        )));
    }
    dfu_pkg::genpkg_for(Kind::Bootloader, stem, sd.fwid, &image)
}

/// Reads `uf2_path`, builds the package and writes it to `out` (which must not exist).
///
/// # Errors
///
/// Any error of [`pack`], an unreadable input or an existing or unwritable output.
pub fn pack_file(uf2_path: &Path, expect: &Expect<'_>, out: &Path) -> Result<()> {
    write_package(uf2_path, expect.bootloader.board, out, |uf2, stem| {
        pack(uf2, expect, stem)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::otafix::tests::updater_with;
    use crate::table::Board;

    const STRINGS: &str = "UF2 Bootloader gdfu-2026.12.3-em1 lib/nrfx\0Board-ID: HT-n5262\r\n\0";

    fn updater(markers: &str) -> Vec<u8> {
        updater_with(format!("{STRINGS}{markers}").as_bytes())
    }

    fn expect() -> Expect<'static> {
        Expect {
            bootloader: otafix::Expect {
                board: Board::HeltecT114,
                version: "gdfu-2026.12.3-em1",
                board_id: "HT-n5262",
                softdevice: "S140 6.1.1",
            },
            gdfu_board: 1,
            band: Band::B915,
        }
    }

    fn refused(uf2: &[u8], e: &Expect<'_>) -> String {
        pack(uf2, e, "x").unwrap_err().to_string()
    }

    #[test]
    fn a_matching_updater_is_packed_without_a_softdevice_string() {
        let uf2 = updater("GDFU-RF:b1:p3\0");
        let zip = pack(&uf2, &expect(), "t114_update").unwrap();
        let img = otafix::bootloader_image(&uf2).unwrap();
        let dat = dfu_pkg::init_packet_for(Kind::Bootloader, 0x00B6, &img);
        assert!(zip.windows(dat.len()).any(|w| w == dat));
    }

    #[test]
    fn each_band_has_its_own_profile() {
        for (band, marker) in [
            (Band::B433, "GDFU-RF:b1:p1\0"),
            (Band::B868, "GDFU-RF:b1:p2\0"),
            (Band::B915, "GDFU-RF:b1:p3\0"),
        ] {
            let mut e = expect();
            e.band = band;
            pack(&updater(marker), &e, "x").unwrap();
        }
        assert_eq!(Band::parse("868"), Some(Band::B868));
        assert_eq!(Band::parse("900"), None);
    }

    #[test]
    fn a_missing_or_wrong_marker_or_band_is_refused() {
        for marker in [
            "",
            "GDFU-RF:b4:p3\0",  // another board
            "GDFU-RF:b1:p2\0",  // another band
            "GDFU-RF:b11:p3\0", // a board number that only starts the same
            "GDFU-RF:b1:p33\0",
            "GDFU-RF:b1:p3", // not NUL terminated
        ] {
            let err = refused(&updater(marker), &expect());
            assert!(err.contains("does not say"), "{marker:?}: {err}");
        }
    }

    #[test]
    fn a_second_marker_is_refused() {
        for second in ["GDFU-RF:b1:p2\0", "GDFU-RF:b1:p3\0", "GDFU-RF:"] {
            let err = refused(&updater(&format!("GDFU-RF:b1:p3\0{second}")), &expect());
            assert!(err.contains("2 radio markers"), "{second:?}: {err}");
        }
    }

    #[test]
    fn a_wrong_version_board_id_or_softdevice_is_refused() {
        let uf2 = updater("GDFU-RF:b1:p3\0");
        let mut e = expect();
        e.bootloader.version = "gdfu-2026.12.3";
        assert!(refused(&uf2, &e).contains("does not say"));
        e.bootloader.version = "0.9.2";
        assert!(refused(&uf2, &e).contains("not a GDFU version"));
        let mut e = expect();
        e.bootloader.board_id = "HT-n526";
        assert!(refused(&uf2, &e).contains("does not say"));
        let mut e = expect();
        e.bootloader.softdevice = "S140 7.3.0";
        assert!(refused(&uf2, &e).contains("runs S140 6.1.1"));
        assert!(pack(&uf2[..uf2.len() - 1], &expect(), "x").is_err());
    }

    #[test]
    fn pack_file_refuses_to_overwrite() {
        let dir = std::env::temp_dir().join(format!("xtask-gdfu-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (src, out) = (dir.join("u.uf2"), dir.join("t114_update.zip"));
        std::fs::write(&src, updater("GDFU-RF:b1:p3\0")).unwrap();
        pack_file(&src, &expect(), &out).unwrap();
        assert!(pack_file(&src, &expect(), &out).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
