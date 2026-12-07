//! The nRF52 legacy DFU package (`<stem>-ota.zip`) for the Adafruit bootloader, byte-compatible
//! with `adafruit-nrfutil dfu genpkg --dev-type 0x0052 --sd-req <id> --application <bin>`. The
//! same writer makes a bootloader-only package ([`Kind::Bootloader`], the OTAFIX updaters; see
//! `otafix.rs`).
//!
//! The package is a stored (uncompressed) zip with a fixed timestamp, so the same input always
//! gives the same file. Its members are `manifest.json`, `<stem>.dat` (the init packet) and
//! `<stem>.bin` (the application, flashed at the board's application base).

use std::path::Path;

use crate::table::Image;
use crate::{Error, Result};

/// Device type of the nRF52 family in the init packet.
const DEV_TYPE: u16 = 0x0052;
/// Device revision of an application package: any.
const DEV_REV: u16 = 0xFFFF;
/// Device revision of a bootloader package. The Adafruit bootloader takes a bootloader or
/// SoftDevice update only with this "unlock" revision (`ADAFRUIT_DEV_REV` for the nRF52840 in
/// its `dfu_init.c`).
const BOOTLOADER_DEV_REV: u16 = 52840;
/// Application version: unset.
const APP_VER: u32 = 0xFFFF_FFFF;

/// What a DFU package carries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// An application, flashed at the board's application base.
    Application,
    /// A bootloader image only (no SoftDevice), copied into place by the MBR after the transfer.
    Bootloader,
}

impl Kind {
    /// The key of the image in `manifest.json`.
    const fn key(self) -> &'static str {
        match self {
            Kind::Application => "application",
            Kind::Bootloader => "bootloader",
        }
    }

    /// The device revision of the init packet.
    const fn dev_rev(self) -> u16 {
        match self {
            Kind::Application => DEV_REV,
            Kind::Bootloader => BOOTLOADER_DEV_REV,
        }
    }
}

/// CRC-16/CCITT-FALSE (poly 0x1021, init 0xFFFF, no reflection, no final xor).
pub fn crc16(data: &[u8]) -> u16 {
    let mut crc = 0xFFFFu16;
    for &b in data {
        crc ^= u16::from(b) << 8;
        for _ in 0..8 {
            crc = if crc & 0x8000 != 0 {
                (crc << 1) ^ 0x1021
            } else {
                crc << 1
            };
        }
    }
    crc
}

/// CRC-32 (IEEE, as the zip format uses).
fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        crc ^= u32::from(b);
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

/// The 14-byte legacy init packet: device type, revision, application version, the SoftDevice
/// count (1) and ID, and the CRC-16 of the application; all little-endian.
#[cfg(test)]
pub fn init_packet(sd_req: u16, app: &[u8]) -> [u8; 14] {
    init_packet_for(Kind::Application, sd_req, app)
}

/// The init packet of an image of `kind`.
pub fn init_packet_for(kind: Kind, sd_req: u16, app: &[u8]) -> [u8; 14] {
    let mut p = [0u8; 14];
    p[0..2].copy_from_slice(&DEV_TYPE.to_le_bytes());
    p[2..4].copy_from_slice(&kind.dev_rev().to_le_bytes());
    p[4..8].copy_from_slice(&APP_VER.to_le_bytes());
    p[8..10].copy_from_slice(&1u16.to_le_bytes());
    p[10..12].copy_from_slice(&sd_req.to_le_bytes());
    p[12..14].copy_from_slice(&crc16(app).to_le_bytes());
    p
}

/// `manifest.json` as `adafruit-nrfutil` writes it (4-space indent, no trailing newline).
#[cfg(test)]
pub fn manifest(stem: &str, sd_req: u16, app: &[u8]) -> String {
    manifest_for(Kind::Application, stem, sd_req, app)
}

/// The `manifest.json` of an image of `kind`.
pub fn manifest_for(kind: Kind, stem: &str, sd_req: u16, app: &[u8]) -> String {
    let (key, dev_rev) = (kind.key(), kind.dev_rev());
    format!(
        r#"{{
    "manifest": {{
        "{key}": {{
            "bin_file": "{stem}.bin",
            "dat_file": "{stem}.dat",
            "init_packet_data": {{
                "application_version": {APP_VER},
                "device_revision": {dev_rev},
                "device_type": {DEV_TYPE},
                "firmware_crc16": {},
                "softdevice_req": [
                    {sd_req}
                ]
            }}
        }},
        "dfu_version": 0.5
    }}
}}"#,
        crc16(app)
    )
}

/// Writes a stored zip of `files` with the fixed timestamp 1980-01-01 00:00.
fn zip_stored(files: &[(&str, &[u8])]) -> Result<Vec<u8>> {
    const TOO_BIG: &str = "DFU package member too large for a zip";
    // MS-DOS date for 1980-01-01 (day 1, month 1, year 0), time 0.
    const DOS_DATE: u16 = 0x0021;
    let mut out = Vec::new();
    let mut central = Vec::new();
    for &(name, data) in files {
        let offset = u32::try_from(out.len()).map_err(|_| Error::from(TOO_BIG))?;
        let size = u32::try_from(data.len()).map_err(|_| Error::from(TOO_BIG))?;
        let nlen = u16::try_from(name.len()).map_err(|_| Error::from(TOO_BIG))?;
        let crc = crc32(data);
        // Fields shared by the local and central headers, from "version needed" on.
        let mut common = Vec::new();
        common.extend_from_slice(&20u16.to_le_bytes()); // version needed
        common.extend_from_slice(&0u16.to_le_bytes()); // flags
        common.extend_from_slice(&0u16.to_le_bytes()); // method: stored
        common.extend_from_slice(&0u16.to_le_bytes()); // time
        common.extend_from_slice(&DOS_DATE.to_le_bytes());
        common.extend_from_slice(&crc.to_le_bytes());
        common.extend_from_slice(&size.to_le_bytes()); // compressed
        common.extend_from_slice(&size.to_le_bytes()); // uncompressed
        common.extend_from_slice(&nlen.to_le_bytes());
        common.extend_from_slice(&0u16.to_le_bytes()); // extra length

        out.extend_from_slice(&0x0403_4B50u32.to_le_bytes());
        out.extend_from_slice(&common);
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(data);

        central.extend_from_slice(&0x0201_4B50u32.to_le_bytes());
        central.extend_from_slice(&20u16.to_le_bytes()); // version made by
        central.extend_from_slice(&common);
        central.extend_from_slice(&0u16.to_le_bytes()); // comment length
        central.extend_from_slice(&0u16.to_le_bytes()); // disk number
        central.extend_from_slice(&0u16.to_le_bytes()); // internal attributes
        central.extend_from_slice(&0u32.to_le_bytes()); // external attributes
        central.extend_from_slice(&offset.to_le_bytes());
        central.extend_from_slice(name.as_bytes());
    }
    let cd_offset = u32::try_from(out.len()).map_err(|_| Error::from(TOO_BIG))?;
    let cd_size = u32::try_from(central.len()).map_err(|_| Error::from(TOO_BIG))?;
    let count = u16::try_from(files.len()).map_err(|_| Error::from(TOO_BIG))?;
    out.extend_from_slice(&central);
    out.extend_from_slice(&0x0605_4B50u32.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes()); // this disk
    out.extend_from_slice(&0u16.to_le_bytes()); // central directory disk
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&cd_size.to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes()); // comment length
    Ok(out)
}

/// Builds the DFU package for the application `app` (the flat image from the application base).
pub fn genpkg(stem: &str, sd_req: u16, app: &[u8]) -> Result<Vec<u8>> {
    genpkg_for(Kind::Application, stem, sd_req, app)
}

/// Builds the DFU package for the image `app` of `kind`. `sd_req` is the one SoftDevice the
/// bootloader must find installed.
pub fn genpkg_for(kind: Kind, stem: &str, sd_req: u16, app: &[u8]) -> Result<Vec<u8>> {
    let manifest = manifest_for(kind, stem, sd_req, app);
    let dat = init_packet_for(kind, sd_req, app);
    let (bin_name, dat_name) = (format!("{stem}.bin"), format!("{stem}.dat"));
    zip_stored(&[
        ("manifest.json", manifest.as_bytes()),
        (&dat_name, &dat),
        (&bin_name, app),
    ])
}

/// Writes `<out>/<stem>-ota.zip` from `<out>/<stem>.bin` for an nRF52 node or tool image (the
/// `maint` and `wipe` images, which the web flasher puts on a node over DFU). Images of boards
/// without a SoftDevice ID and debug-only images (`bringup`, `p256-selftest`) get no package.
pub fn write_for_image(img: &Image, stem: &str, out: &Path) -> Result<()> {
    if img.role.is_dev() {
        return Ok(());
    }
    let Some(sd_req) = img.board.sd_fwid() else {
        return Ok(());
    };
    let bin_path = out.join(format!("{stem}.bin"));
    let app = std::fs::read(&bin_path)?;
    if app.is_empty() {
        return Err(Error::from(format!("{} is empty", bin_path.display())));
    }
    let zip = genpkg(stem, sd_req, &app)?;
    let zip_path = out.join(format!("{stem}-ota.zip"));
    std::fs::write(&zip_path, zip)?;
    println!("    DFU package: {}", zip_path.display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const APP: &[u8] = include_bytes!("../tests/dfu_golden/app.bin");

    /// Reads the members of a stored zip back, checking the headers and CRCs on the way.
    fn members(zip: &[u8]) -> Vec<(String, Vec<u8>)> {
        let u16_at = |o: usize| usize::from(u16::from_le_bytes([zip[o], zip[o + 1]]));
        let u32_at =
            |o: usize| u32::from_le_bytes([zip[o], zip[o + 1], zip[o + 2], zip[o + 3]]) as usize;
        let eocd = zip.len() - 22;
        assert_eq!(u32_at(eocd), 0x0605_4B50);
        let (count, mut cd) = (u16_at(eocd + 10), u32_at(eocd + 16));
        let mut v = Vec::new();
        for _ in 0..count {
            assert_eq!(u32_at(cd), 0x0201_4B50);
            assert_eq!(u16_at(cd + 10), 0, "stored");
            assert_eq!(u16_at(cd + 12), 0, "time");
            assert_eq!(u16_at(cd + 14), 0x0021, "date");
            let (crc, size, nlen) = (u32_at(cd + 16), u32_at(cd + 20), u16_at(cd + 28));
            let off = u32_at(cd + 42);
            let name = String::from_utf8(zip[cd + 46..cd + 46 + nlen].to_vec()).unwrap();
            assert_eq!(u32_at(off), 0x0403_4B50);
            let start = off + 30 + u16_at(off + 26);
            let data = zip[start..start + size].to_vec();
            assert_eq!(crc32(&data) as usize, crc);
            v.push((name, data));
            cd += 46 + nlen;
        }
        v
    }

    #[test]
    fn crc_check_values() {
        assert_eq!(crc16(b"123456789"), 0x29B1);
        assert_eq!(crc16(b""), 0xFFFF);
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
    }

    #[test]
    fn init_packet_layout() {
        let p = init_packet(0x00B6, b"123456789");
        assert_eq!(
            p,
            [
                0x52, 0, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 1, 0, 0xB6, 0, 0xB1, 0x29
            ]
        );
    }

    #[test]
    fn matches_adafruit_nrfutil() {
        let golden = [
            (
                0x00B6u16,
                &include_bytes!("../tests/dfu_golden/rak.dat")[..],
                include_str!("../tests/dfu_golden/rak.manifest.json"),
            ),
            (
                0x0123,
                &include_bytes!("../tests/dfu_golden/xiao.dat")[..],
                include_str!("../tests/dfu_golden/xiao.manifest.json"),
            ),
        ];
        for (sd, dat, man) in golden {
            assert_eq!(init_packet(sd, APP), dat);
            assert_eq!(manifest("app", sd, APP), man);
            let m = members(&genpkg("app", sd, APP).unwrap());
            let names: Vec<_> = m.iter().map(|(n, _)| n.as_str()).collect();
            assert_eq!(names, ["manifest.json", "app.dat", "app.bin"]);
            assert_eq!(m[0].1, man.as_bytes());
            assert_eq!(m[1].1, dat);
            assert_eq!(m[2].1, APP);
        }
    }

    #[test]
    fn the_package_is_deterministic() {
        assert_eq!(
            genpkg("a", 1, b"xyz").unwrap(),
            genpkg("a", 1, b"xyz").unwrap()
        );
        let m = members(&genpkg("a", 1, b"").unwrap());
        assert_eq!(m.len(), 3);
        assert!(m[2].1.is_empty());
    }

    #[test]
    fn non_nrf52_boards_get_no_package() {
        let img = crate::table::IMAGES
            .iter()
            .find(|i| i.board.sd_fwid().is_none())
            .unwrap();
        // Nothing is read, so a missing directory is fine.
        write_for_image(img, "x", Path::new("/nonexistent")).unwrap();
    }

    #[test]
    fn debug_images_get_no_package() {
        use crate::table::{Board, Role, find};
        for (b, r) in [
            (Board::Xiao, Role::Bringup),
            (Board::HeltecT1, Role::P256Selftest),
        ] {
            let img = find(b, r).unwrap();
            assert!(img.board.sd_fwid().is_some());
            // Nothing is read, so a missing directory is fine.
            write_for_image(img, "x", Path::new("/nonexistent")).unwrap();
        }
        // A node image and the tool images are packaged (so their .bin is read).
        for (b, r) in [
            (Board::Rak3401, Role::Companion),
            (Board::Rak3401, Role::Maint),
            (Board::Rak4631, Role::Companion),
            (Board::Rak4631, Role::Wipe),
            (Board::Xiao, Role::Wipe),
        ] {
            let img = find(b, r).unwrap();
            assert!(write_for_image(img, "x", Path::new("/nonexistent")).is_err());
        }
    }

    #[test]
    fn tool_images_get_a_package() {
        use crate::table::{Board, Role, find};
        let dir = std::env::temp_dir().join(format!("xtask-dfu-tool-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("t_wipe.bin"), APP).unwrap();
        let img = find(Board::Xiao, Role::Wipe).unwrap();
        write_for_image(img, "t_wipe", &dir).unwrap();
        let zip = std::fs::read(dir.join("t_wipe-ota.zip")).unwrap();
        assert_eq!(zip, genpkg("t_wipe", 0x0123, APP).unwrap());
        // An empty image is refused.
        std::fs::write(dir.join("e_wipe.bin"), b"").unwrap();
        assert!(write_for_image(img, "e_wipe", &dir).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_bootloader_package_has_the_unlock_revision_and_its_own_key() {
        let bl = b"bootloader bytes";
        let p = init_packet_for(Kind::Bootloader, 0x0123, bl);
        assert_eq!(&p[2..4], &52840u16.to_le_bytes());
        assert_eq!(p[..2], [0x52, 0]);
        assert_eq!(&p[10..12], &[0x23, 0x01]);
        let m = manifest_for(Kind::Bootloader, "b", 0x0123, bl);
        assert!(m.contains("\"bootloader\": {") && !m.contains("\"application\""));
        assert!(m.contains("\"device_revision\": 52840"));
        let z = members(&genpkg_for(Kind::Bootloader, "b", 0x0123, bl).unwrap());
        let names: Vec<_> = z.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, ["manifest.json", "b.dat", "b.bin"]);
        assert_eq!(z[1].1, p);
        assert_eq!(z[2].1, bl);
        // The application package is unchanged by the generalisation.
        assert_eq!(
            init_packet(0x0123, bl),
            init_packet_for(Kind::Application, 0x0123, bl)
        );
    }
}
