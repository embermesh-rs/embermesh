//! What each board keeps in its flash, and which files a backup of it holds.
//!
//! The windows are fixed per board. A manifest, a backup and a restore all take their file names
//! and sizes from here, so a restore can never reach outside them (and never UICR).

use crate::table::Board;
use crate::{Error, Result};

/// Where a file's bytes live.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Space {
    /// The nRF54L15 RRAM.
    Rram,
    /// The internal flash of an nRF52840.
    Flash,
    /// The external QSPI flash.
    Qspi,
    /// The SPI flash of an ESP32-S3, from address 0.
    EspFlash,
    /// A user-supplied image; it is not read from the board.
    Stock,
}

/// One file of a backup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileSpec {
    /// File name in the backup directory.
    pub name: &'static str,
    /// Where the bytes live.
    pub space: Space,
    /// Base address in that space (0 for `Stock`).
    pub addr: u32,
    /// Exact size in bytes; `None`: any size.
    pub size: Option<u32>,
}

/// The chip name of the nRF54L15 boards, in `board.txt` and for probe-rs.
pub const NRF54L15: &str = "nRF54L15";
/// The chip name of the nRF52840 boards.
pub const NRF52840: &str = "nRF52840";
/// The chip name of the ESP32-S3 boards, in `board.txt`.
pub const ESP32S3: &str = "ESP32-S3";

/// The backup layout of one board.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Layout {
    /// The board.
    pub board: Board,
    /// The chip name as written in `board.txt` (and, for the nRF54L15, as probe-rs knows it).
    pub chip: &'static str,
    /// The files a manifest may list, apart from `board.txt`.
    pub files: &'static [FileSpec],
    /// Whether backup, restore and recover work for this board yet.
    pub implemented: bool,
}

impl Layout {
    /// The spec of a file name, if this board has such a file.
    pub fn file(&self, name: &str) -> Option<&'static FileSpec> {
        self.files.iter().find(|f| f.name == name)
    }

    /// The files that are read from the board, in backup order.
    pub fn regions(&self) -> impl Iterator<Item = &'static FileSpec> {
        self.files.iter().filter(|f| f.space != Space::Stock)
    }
}

const fn spec(name: &'static str, space: Space, addr: u32, size: u32) -> FileSpec {
    FileSpec {
        name,
        space,
        addr,
        size: Some(size),
    }
}

const fn stock(name: &'static str) -> FileSpec {
    FileSpec {
        name,
        space: Space::Stock,
        addr: 0,
        size: None,
    }
}

/// The bond store of an nRF52840, below `/lfs`.
const BOND52: u32 = 0xD_0000;
const BOND52_LEN: u32 = 0x4000;
const LFS52: u32 = 0xD_4000;
const LFS52_LEN: u32 = 0x2_0000;
/// Size of the QSPI flash of the boards that have one.
const EXT_LEN: u32 = 0x20_0000;

const XIAO54: Layout = Layout {
    board: Board::Xiao54,
    chip: NRF54L15,
    files: &[
        spec("lfs.bin", Space::Rram, 0x14E000, 0x17000),
        spec("bond.bin", Space::Rram, 0x14A000, 0x4000),
        spec("full.bin", Space::Rram, 0x0, 0x165000),
        stock("stock.hex"),
    ],
    implemented: true,
};

/// The AB Labs XIAO LR2021 carrier: the XIAO nRF54L15's RRAM layout (ZephCore's board uses the
/// same `/lfs` window, so an in-place upgrade from it and a restore both work).
const XIAO54_LR2021: Layout = Layout {
    board: Board::Xiao54Lr2021,
    ..XIAO54
};

const XIAO52: Layout = Layout {
    board: Board::Xiao,
    chip: NRF52840,
    files: &[
        spec("lfs.bin", Space::Flash, LFS52, LFS52_LEN),
        spec("bond.bin", Space::Flash, BOND52, BOND52_LEN),
        spec("app.bin", Space::Flash, 0x27000, BOND52 - 0x27000),
        spec("ext.bin", Space::Qspi, 0, EXT_LEN),
        stock("stock.uf2"),
    ],
    implemented: true,
};

const T1: Layout = Layout {
    board: Board::HeltecT1,
    chip: NRF52840,
    files: &[
        spec("lfs.bin", Space::Flash, LFS52, LFS52_LEN),
        spec("bond.bin", Space::Flash, BOND52, BOND52_LEN),
        spec("app.bin", Space::Flash, 0x26000, BOND52 - 0x26000),
        stock("stock.uf2"),
    ],
    implemented: true,
};

const RAK: Layout = Layout {
    board: Board::Rak3401,
    chip: NRF52840,
    files: &[
        spec("lfs.bin", Space::Flash, LFS52, LFS52_LEN),
        spec("bond.bin", Space::Flash, BOND52, BOND52_LEN),
        spec("app.bin", Space::Flash, 0x26000, BOND52 - 0x26000),
        stock("stock.uf2"),
    ],
    implemented: true,
};

const TECHO: Layout = Layout {
    board: Board::Techo,
    chip: NRF52840,
    files: &[
        spec("lfs.bin", Space::Flash, LFS52, LFS52_LEN),
        spec("bond.bin", Space::Flash, BOND52, BOND52_LEN),
        spec("app.bin", Space::Flash, 0x26000, BOND52 - 0x26000),
        spec("ext.bin", Space::Qspi, 0, EXT_LEN),
        stock("stock.uf2"),
    ],
    implemented: true,
};

/// The XIAO ESP32-S3 (8 MB flash). The bond store and `/lfs` sit where ZephCore keeps its
/// settings partition and `/lfs`, so an in-place upgrade keeps `/lfs`.
pub const XIAO_S3: Layout = Layout {
    board: Board::XiaoEsp32s3,
    chip: ESP32S3,
    files: &[
        spec("lfs.bin", Space::EspFlash, 0x3A_0000, 0x6_0000),
        spec("bond.bin", Space::EspFlash, 0x39_C000, 0x4000),
        spec("full.bin", Space::EspFlash, 0x0, 0x80_0000),
    ],
    implemented: true,
};

/// The RAK3112 (16 MB flash).
pub const RAK3112: Layout = Layout {
    board: Board::Rak3112,
    chip: ESP32S3,
    files: &[
        spec("lfs.bin", Space::EspFlash, 0xFA_0000, 0x6_0000),
        spec("bond.bin", Space::EspFlash, 0xF9_C000, 0x4000),
        spec("full.bin", Space::EspFlash, 0x0, 0x100_0000),
    ],
    implemented: true,
};

/// The layout of `board`.
pub const fn layout(board: Board) -> &'static Layout {
    match board {
        Board::Xiao => &XIAO52,
        Board::HeltecT1 => &T1,
        Board::Rak3401 => &RAK,
        Board::Techo => &TECHO,
        Board::Xiao54 => &XIAO54,
        Board::Xiao54Lr2021 => &XIAO54_LR2021,
        Board::XiaoEsp32s3 => &XIAO_S3,
        Board::Rak3112 => &RAK3112,
    }
}

/// The `bonds` and `lfs` rows of an ESP-IDF partition CSV: `(name, offset, size)`. Comments (`#`)
/// and rows of other partitions are skipped.
///
/// # Errors
///
/// A `bonds` or `lfs` row that does not have five columns or whose offset or size is not a
/// number.
pub fn csv_windows(text: &str) -> Result<Vec<(String, u32, u32)>> {
    fn num(s: &str) -> Option<u32> {
        let s = s.trim();
        match s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
            Some(h) => u32::from_str_radix(h, 16).ok(),
            None => s.parse().ok(),
        }
    }
    let mut rows = Vec::new();
    for line in text.lines() {
        let line = line.split('#').next().unwrap_or("").trim();
        let cols: Vec<&str> = line.split(',').map(str::trim).collect();
        if !matches!(cols[0], "bonds" | "lfs") {
            continue;
        }
        let (Some(off), Some(size)) = (
            cols.get(3).and_then(|c| num(c)),
            cols.get(4).and_then(|c| num(c)),
        ) else {
            return Err(Error::from(format!(
                "the partition table row `{}` has no usable offset and size",
                cols[0]
            )));
        };
        rows.push((cols[0].to_owned(), off, size));
    }
    Ok(rows)
}

/// Checks that the `bonds` and `lfs` rows of the partition CSV `text` are the layout's
/// `bond.bin` and `lfs.bin` windows, so that what `flash` writes is what backup and restore cut.
///
/// # Errors
///
/// A row is missing or repeated, or is not at the layout's window.
pub fn check_csv(l: &Layout, text: &str) -> Result<()> {
    let rows = csv_windows(text)?;
    for (label, file) in [("bonds", "bond.bin"), ("lfs", "lfs.bin")] {
        let want = l.file(file).and_then(|f| f.size.map(|n| (f.addr, n)));
        let mut have = rows.iter().filter(|r| r.0 == label);
        match (have.next(), have.next(), want) {
            (Some(r), None, Some(w)) if (r.1, r.2) == w => {}
            _ => {
                return Err(Error::from(format!(
                    "the partition table of {} does not have exactly one `{label}` row at the \
                     {file} window of the backup layout; refusing",
                    l.board
                )));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::table::IMAGES;

    #[test]
    fn xiao54_has_todays_windows() {
        let l = layout(Board::Xiao54);
        let at = |n: &str| {
            let f = l.file(n).unwrap();
            (f.addr, f.size)
        };
        assert_eq!(at("lfs.bin"), (0x14E000, Some(0x17000)));
        assert_eq!(at("bond.bin"), (0x14A000, Some(0x4000)));
        assert_eq!(at("full.bin"), (0, Some(0x165000)));
        assert_eq!(at("stock.hex").1, None);
        let names: Vec<_> = l.regions().map(|f| f.name).collect();
        assert_eq!(names, ["lfs.bin", "bond.bin", "full.bin"]);
        // Nothing reaches UICR at 0x00FFD000.
        assert!(l.regions().all(|f| f.addr + f.size.unwrap() < 0x00FF_D000));
        assert!(l.implemented);
    }

    #[test]
    fn the_lr2021_carrier_has_the_xiao54_windows_under_its_own_board() {
        let (a, b) = (layout(Board::Xiao54), layout(Board::Xiao54Lr2021));
        assert_eq!(b.board, Board::Xiao54Lr2021);
        assert_eq!(
            (a.chip, a.files, a.implemented),
            (b.chip, b.files, b.implemented)
        );
        assert_eq!(b.chip, NRF54L15);
        // board.txt of a backup names the carrier, not the XIAO.
        assert_ne!(a.board, b.board);
    }

    #[test]
    fn nrf52_apps_start_at_the_table_base_and_end_at_the_bond_store() {
        for board in [Board::Xiao, Board::HeltecT1, Board::Rak3401, Board::Techo] {
            let l = layout(board);
            assert!(l.implemented, "{board}");
            let app = l.file("app.bin").unwrap();
            let bases: Vec<u32> = IMAGES
                .iter()
                .filter(|i| i.board == board)
                .map(|i| i.base)
                .collect();
            assert!(!bases.is_empty());
            assert!(bases.iter().all(|b| *b == app.addr), "{board}");
            assert_eq!(app.addr + app.size.unwrap(), 0xD0000, "{board}");
            let bond = l.file("bond.bin").unwrap();
            let lfs = l.file("lfs.bin").unwrap();
            assert_eq!((bond.addr, bond.size), (0xD0000, Some(0x4000)));
            assert_eq!((lfs.addr, lfs.size), (0xD4000, Some(0x20000)));
            assert_eq!(lfs.addr + lfs.size.unwrap(), 0xF4000, "bootloader start");
            let ext = l.file("ext.bin").map(|e| e.size);
            let want = matches!(board, Board::Xiao | Board::Techo).then_some(Some(0x20_0000));
            assert_eq!(ext, want, "{board}");
            assert_eq!(l.file("stock.uf2").unwrap().size, None);
            assert_eq!(l.chip, "nRF52840");
        }
    }

    #[test]
    fn every_board_has_a_layout_for_itself() {
        for b in Board::ALL {
            assert_eq!(layout(b).board, b);
            assert!(layout(b).file("lfs.bin").is_some());
        }
    }

    #[test]
    fn esp32s3_layouts_have_the_partition_windows() {
        let at = |l: &Layout, n: &str| {
            let f = l.file(n).unwrap();
            assert_eq!(f.space, Space::EspFlash);
            (f.addr, f.size.unwrap())
        };
        assert_eq!(at(&XIAO_S3, "full.bin"), (0, 0x80_0000));
        assert_eq!(at(&XIAO_S3, "lfs.bin"), (0x3A_0000, 0x6_0000));
        assert_eq!(at(&XIAO_S3, "bond.bin"), (0x39_C000, 0x4000));
        assert_eq!(at(&RAK3112, "full.bin"), (0, 0x100_0000));
        assert_eq!(at(&RAK3112, "lfs.bin"), (0xFA_0000, 0x6_0000));
        assert_eq!(at(&RAK3112, "bond.bin"), (0xF9_C000, 0x4000));
        for l in [&XIAO_S3, &RAK3112] {
            assert_eq!(l.chip, ESP32S3);
            let (full, size) = at(l, "full.bin");
            for n in ["lfs.bin", "bond.bin"] {
                let (a, s) = at(l, n);
                assert!(a.is_multiple_of(0x1000) && s.is_multiple_of(0x1000), "{n}");
                assert!(full <= a && a + s <= full + size, "{n} inside full.bin");
            }
            // The bond store sits right below /lfs, as in the partition tables.
            assert_eq!(at(l, "bond.bin").0 + 0x4000, at(l, "lfs.bin").0);
            assert_eq!(layout(l.board), l);
        }
    }

    fn check(l: &Layout, text: &str) {
        check_csv(l, text).unwrap();
    }

    /// The OTA tables: otadata and two application slots, the bond and `/lfs` windows unchanged.
    const XIAO_OTA_CSV: &str = "nvs,      data, nvs,       0x9000,   0x4000\n\
                                otadata,  data, ota,       0xD000,   0x2000\n\
                                phy_init, data, phy,       0xF000,   0x1000\n\
                                ota_0,    app,  ota_0,     0x10000,  0x1C6000   # slot0\n\
                                ota_1,    app,  ota_1,     0x1E0000, 0x1BC000\n\
                                bonds,    data, undefined, 0x39C000, 0x4000\n\
                                lfs,      data, littlefs,  0x3A0000, 0x60000\n";
    const RAK_OTA_CSV: &str = "otadata, data, ota, 0xD000, 0x2000\n\
                               ota_0, app, ota_0, 0x10000, 0x7C6000\n\
                               ota_1, app, ota_1, 0x7E0000, 0x7BC000\n\
                               bonds, data, undefined, 0xF9C000, 0x4000\n\
                               lfs, data, littlefs, 0xFA0000, 0x60000\n";

    #[test]
    fn the_partition_csv_parser_reads_the_design_tables() {
        check(&XIAO_S3, XIAO_OTA_CSV);
        check(&RAK3112, RAK_OTA_CSV);
        // Only the bond and /lfs rows are compared: the other board's table is refused.
        assert!(check_csv(&RAK3112, XIAO_OTA_CSV).is_err());
        assert!(check_csv(&XIAO_S3, RAK_OTA_CSV).is_err());
    }

    #[test]
    fn the_table_before_ota_still_has_our_windows() {
        // A node flashed before the OTA tables (one `factory` app) keeps the same bond and /lfs
        // windows, so backup, restore and flash treat it as ours.
        let xiao = "nvs,      data, nvs,       0x9000,   0x6000\n\
                    phy_init, data, phy,       0xf000,   0x1000\n\
                    factory,  app,  factory,   0x10000,  0x1C6000   # slot0\n\
                    # 0x1D6000..0x39C000 reserved\n\
                    bonds,    data, undefined, 0x39C000, 0x4000\n\
                    lfs,      data, littlefs,  0x3A0000, 0x60000\n";
        check(&XIAO_S3, xiao);
        let rak = "factory, app, factory, 0x10000, 0x7C6000\n\
                   bonds, data, undefined, 0xF9C000, 0x4000\n\
                   lfs, data, littlefs, 0xFA0000, 0x60000\n";
        check(&RAK3112, rak);
    }

    #[test]
    fn full_backups_cover_otadata_and_both_slots() {
        // full.bin is the whole flash, so it holds otadata and both slots; bond.bin and lfs.bin
        // never reach into a slot.
        for (l, csv) in [(&XIAO_S3, XIAO_OTA_CSV), (&RAK3112, RAK_OTA_CSV)] {
            let full = l.file("full.bin").unwrap();
            let end = full.addr + full.size.unwrap();
            for line in csv.lines() {
                let cols: Vec<&str> = line.split('#').next().unwrap().split(',').collect();
                if cols.len() != 5 || !matches!(cols[0].trim(), "otadata" | "ota_0" | "ota_1") {
                    continue;
                }
                let num = |s: &str| u32::from_str_radix(s.trim().trim_start_matches("0x"), 16);
                let (off, len) = (num(cols[3]).unwrap(), num(cols[4]).unwrap());
                assert!(full.addr <= off && off + len <= end, "{line}");
                for n in ["bond.bin", "lfs.bin"] {
                    let f = l.file(n).unwrap();
                    let (a, s) = (f.addr, f.size.unwrap());
                    assert!(off + len <= a || a + s <= off, "{line} overlaps {n}");
                }
            }
        }
    }

    #[test]
    fn the_layouts_match_the_firmware_partition_tables() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../fw-esp/partitions");
        assert!(dir.is_dir(), "{} is missing", dir.display());
        for (l, file) in [(&XIAO_S3, "xiao_esp32s3.csv"), (&RAK3112, "rak3112.csv")] {
            let text = std::fs::read_to_string(dir.join(file)).unwrap();
            check(l, &text);
        }
    }

    #[test]
    fn the_firmware_tables_put_otadata_where_flash_may_blank_it() {
        // `flash` blanks the `otadata` row of the table it flashes, if the row is inside the data
        // area below the slots and does not touch the bond store or /lfs.
        use super::super::esp32s3::espflash::OTADATA_AREA;
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../fw-esp/partitions");
        for (l, file) in [(&XIAO_S3, "xiao_esp32s3.csv"), (&RAK3112, "rak3112.csv")] {
            let text = std::fs::read_to_string(dir.join(file)).unwrap();
            let row = |name: &str| -> (u32, u32) {
                let line = text
                    .lines()
                    .map(|l| l.split('#').next().unwrap().trim())
                    .find(|l| l.starts_with(name) && l[name.len()..].trim_start().starts_with(','))
                    .unwrap_or_else(|| panic!("{file}: no {name} row"));
                let c: Vec<&str> = line.split(',').map(str::trim).collect();
                let num = |s: &str| u32::from_str_radix(s.trim_start_matches("0x"), 16).unwrap();
                (num(c[3]), num(c[4]))
            };
            let (off, len) = row("otadata");
            assert!(
                OTADATA_AREA.0 <= off && off + len <= OTADATA_AREA.1,
                "{file}"
            );
            assert!(
                off.is_multiple_of(0x1000) && len.is_multiple_of(0x1000),
                "{file}"
            );
            assert_eq!(
                row("ota_0").0,
                OTADATA_AREA.1,
                "{file}: ota_0 follows the data area"
            );
            for n in ["bond.bin", "lfs.bin"] {
                let f = l.file(n).unwrap();
                assert!(off + len <= f.addr, "{file}: otadata below {n}");
            }
        }
    }

    #[test]
    fn a_csv_that_differs_from_the_layout_is_refused() {
        let xiao =
            "bonds, data, undefined, 0x39C000, 0x4000\nlfs, data, littlefs, 0x3A0000, 0x60000\n";
        assert!(check_csv(&XIAO_S3, xiao).is_ok());
        assert!(check_csv(&RAK3112, xiao).is_err());
        for bad in [
            "",
            "lfs, data, littlefs, 0x3A0000, 0x60000\n",
            "bonds, data, undefined, 0x39C000, 0x4000\nbonds, data, undefined, 0x39C000, 0x4000\nlfs, data, littlefs, 0x3A0000, 0x60000\n",
            "bonds, data, undefined, 0x39C000, 0x4000\nlfs, data, littlefs, 0x3A0000\n",
            "bonds, data, undefined, 0x39C000, 0x4000\nlfs, data, littlefs, 0x3A0000, big\n",
            "bonds, data, undefined, 0x39C000, 0x4000\nlfs, data, littlefs, 0x3A1000, 0x60000\n",
        ] {
            assert!(check_csv(&XIAO_S3, bad).is_err(), "{bad}");
        }
    }
}
