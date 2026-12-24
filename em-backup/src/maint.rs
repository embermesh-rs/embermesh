//! The INFO reply of the `maint` tool image, checked against what a board's layout says.
//!
//! The device is untrusted input: nothing in INFO sizes anything. The regions it offers must
//! equal the layout exactly. `cargo xtask` and the web flasher both call [`check_info`].

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::fmt::Write as _;

use em_maint::args::{FLAG_WRITE_DISABLED, Info};
use em_maint::{PROTOCOL_VERSION, Region};

use crate::drive::clean_name;
use crate::layout::FileSpec;
use crate::{Error, ErrorKind, Result};

/// A file of the backup that the device offers a region for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CheckedFile {
    /// The file name (`bond.bin`, `lfs.bin` or `ext.bin`).
    pub file: &'static str,
    /// The maint region it is read from.
    pub region: Region,
    /// Its exact length.
    pub len: u32,
}

/// What INFO told, after it was checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Checked {
    /// The device id: 16 upper-case hex digits.
    pub device_id: String,
    /// The board name, cleaned.
    pub board: String,
    /// Whether WRITE_SECTOR is refused (a short watchdog).
    pub write_disabled: bool,
    /// The running watchdog's timeout, 0 if none.
    pub wdt_ms: u32,
    /// Whether `/ext` is offered.
    pub has_ext: bool,
    /// The files the regions map to, in the order bond, lfs, ext.
    pub files: Vec<CheckedFile>,
}

fn err(msg: impl Into<String>) -> Error {
    Error::new(ErrorKind::Maint, msg)
}

/// Checks an INFO reply against the layout (`board`, `files`) of the board. If `expect_device`
/// is given, the device id must equal it (case-insensitively).
///
/// # Errors
///
/// A protocol version other than ours, a device id other than `expect_device`, a region whose
/// base or length differs from the layout, a region the layout does not have, or a missing
/// `/ext` on a board that has one. All are [`ErrorKind::Maint`].
pub fn check_info(
    info: &Info,
    board_name: &str,
    layout_files: &[FileSpec],
    expect_device: Option<&str>,
) -> Result<Checked> {
    if info.protocol != PROTOCOL_VERSION {
        return Err(err(format!(
            "the device speaks maint protocol {}, this tool speaks {PROTOCOL_VERSION}",
            info.protocol
        )));
    }
    let mut id = String::with_capacity(16);
    for b in info.device_id {
        // Writing to a String cannot fail.
        let _ = write!(id, "{b:02X}");
    }
    if let Some(serial) = expect_device
        && !id.eq_ignore_ascii_case(serial)
    {
        return Err(err(format!(
            "the maint image reports device id {id}, not {serial}; refusing"
        )));
    }
    let board = clean_name(info.board());
    let expect = [
        (Region::Bond, "bond.bin"),
        (Region::Lfs, "lfs.bin"),
        (Region::Ext, "ext.bin"),
    ];
    let mut files = Vec::new();
    let mut has_ext = false;
    for (region, file) in expect {
        let want = layout_files.iter().find(|f| f.name == file);
        let got = info.region(region);
        match (want, got) {
            (Some(w), Some(g)) => {
                let (base, len) = (w.addr, w.size.unwrap_or(0));
                if (g.base, g.len) != (base, len) {
                    return Err(err(format!(
                        "the device offers {region} at {:#x} (+{:#x}), {board_name} expects {base:#x} (+{len:#x}); \
                         refusing",
                        g.base, g.len
                    )));
                }
                has_ext |= region == Region::Ext;
                files.push(CheckedFile {
                    file: w.name,
                    region,
                    len,
                });
            }
            (Some(_), None) if region == Region::Ext => {
                return Err(err(format!(
                    "{board_name} has an external flash but the device does not offer it (its JEDEC id did \
                     not match); refusing"
                )));
            }
            (Some(_), None) => {
                return Err(err(format!("the device does not offer {region}")));
            }
            (None, Some(_)) => {
                return Err(err(format!(
                    "the device offers {region}, which {board_name} does not have: wrong maint image? refusing"
                )));
            }
            (None, None) => {}
        }
    }
    Ok(Checked {
        device_id: id,
        board,
        write_disabled: info.flags & FLAG_WRITE_DISABLED != 0,
        wdt_ms: info.wdt_ms,
        has_ext,
        files,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::layout;
    use alloc::string::ToString;
    use em_maint::args::RegionInfo;

    const ID: [u8; 8] = [0x01, 0x23, 0x45, 0x67, 0x89, 0xAB, 0xCD, 0xEF];
    const SERIAL: &str = "0123456789ABCDEF";

    fn good(board: &str) -> Info {
        let l = layout(board).unwrap();
        let mut i = Info::new(0, ID, [0; 3], "test board")
            .with_region(RegionInfo {
                region: Region::Bond,
                base: 0xD_0000,
                len: 0x4000,
            })
            .with_region(RegionInfo {
                region: Region::Lfs,
                base: 0xD_4000,
                len: 0x2_0000,
            });
        if l.file("ext.bin").is_some() {
            i = i.with_region(RegionInfo {
                region: Region::Ext,
                base: 0,
                len: 0x20_0000,
            });
        }
        i
    }

    fn check(info: &Info, board: &str, dev: Option<&str>) -> Result<Checked> {
        check_info(info, board, layout(board).unwrap().files, dev)
    }

    #[test]
    fn a_matching_info_passes() {
        for b in [
            "xiao-nrf52840",
            "heltec-t1",
            "rak3401-1w",
            "rak4631",
            "lilygo-techo",
            "heltec-t096",
            "seeed-t1000e",
            "seeed-sensecap-solar",
            "heltec-t114",
            "seeed-wio-tracker-l1",
            "rak-wismesh-tag",
            "elecrow-thinknode-m3",
            "elecrow-thinknode-m1",
            "lilygo-techo-lite",
        ] {
            let c = check(&good(b), b, Some(SERIAL)).unwrap();
            assert_eq!(
                c.has_ext,
                matches!(
                    b,
                    "xiao-nrf52840"
                        | "lilygo-techo"
                        | "seeed-sensecap-solar"
                        | "seeed-wio-tracker-l1"
                        | "elecrow-thinknode-m1"
                )
            );
            assert_eq!(c.files.len(), 2 + usize::from(c.has_ext));
            assert_eq!(c.device_id, SERIAL);
            assert!(!c.write_disabled);
        }
        assert!(check(&good("rak3401-1w"), "rak3401-1w", Some("0123456789abcdef")).is_ok());
        assert!(check(&good("rak3401-1w"), "rak3401-1w", None).is_ok());
    }

    #[test]
    fn info_that_differs_from_the_layout_is_refused() {
        let x = "xiao-nrf52840";
        let mut wrong_protocol = good(x);
        wrong_protocol.protocol = 2;
        let e = check(&wrong_protocol, x, Some(SERIAL)).unwrap_err();
        assert_eq!(e.kind(), ErrorKind::Maint);
        assert!(e.to_string().contains("protocol 2"), "{e}");
        let e = check(&good(x), x, Some("FEDCBA9876543210")).unwrap_err();
        assert!(e.to_string().contains("device id"), "{e}");
        for (region, base, len) in [
            (Region::Bond, 0xD_0000, 0x8000),
            (Region::Lfs, 0xE_0000, 0x2_0000),
            (Region::Ext, 0x1000, 0x20_0000),
        ] {
            let i = good(x).with_region(RegionInfo { region, base, len });
            let e = check(&i, x, None).unwrap_err().to_string();
            assert!(e.contains("expects"), "{region}: {e}");
        }
        let e = check(&good(x), "rak3401-1w", None).unwrap_err().to_string();
        assert!(e.contains("wrong maint image"), "{e}");
        let e = check(&good("rak3401-1w"), x, None).unwrap_err().to_string();
        assert!(e.contains("does not offer it"), "{e}");
        let no_bond = Info::new(0, ID, [0; 3], "b");
        let e = check(&no_bond, "rak3401-1w", None).unwrap_err().to_string();
        assert!(e.contains("does not offer bond"), "{e}");
    }

    #[test]
    fn flags_and_names_are_reported_safely() {
        let i = Info::new(FLAG_WRITE_DISABLED, ID, [0; 3], "bo\u{1b}[2Jard\n")
            .with_region(RegionInfo {
                region: Region::Bond,
                base: 0xD_0000,
                len: 0x4000,
            })
            .with_region(RegionInfo {
                region: Region::Lfs,
                base: 0xD_4000,
                len: 0x2_0000,
            })
            .with_wdt_ms(100);
        let c = check(&i, "rak3401-1w", None).unwrap();
        assert!(c.write_disabled);
        assert_eq!(c.wdt_ms, 100);
        assert!(!c.board.chars().any(char::is_control), "{:?}", c.board);
    }
}
