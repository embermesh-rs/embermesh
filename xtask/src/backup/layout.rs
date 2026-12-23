//! What each board keeps in its flash, and which files a backup of it holds.
//!
//! The windows are fixed per board. A manifest, a backup and a restore all take their file names
//! and sizes from here, so a restore can never reach outside them (and never UICR).

use crate::table::Board;
use crate::{Error, Result};

pub use em_backup::layout::{ESP32S3, FileSpec, NRF54L15, NRF52840, Space};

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

const XIAO54: Layout = Layout {
    board: Board::Xiao54,
    chip: NRF54L15,
    files: em_backup::layout::XIAO54_FILES,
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
    files: em_backup::layout::XIAO52_FILES,
    implemented: true,
};

const T1: Layout = Layout {
    board: Board::HeltecT1,
    chip: NRF52840,
    files: em_backup::layout::T1_FILES,
    implemented: true,
};

const RAK: Layout = Layout {
    board: Board::Rak3401,
    chip: NRF52840,
    files: em_backup::layout::RAK_FILES,
    implemented: true,
};

const TECHO: Layout = Layout {
    board: Board::Techo,
    chip: NRF52840,
    files: em_backup::layout::TECHO_FILES,
    implemented: true,
};

/// The RAK4631 WisBlock core: the RAK3401's layout (the T1's: S140 v6 base 0x26000, no external
/// flash).
const RAK4631: Layout = Layout {
    board: Board::Rak4631,
    chip: NRF52840,
    files: em_backup::layout::RAK4631_FILES,
    implemented: true,
};

/// The Heltec Mesh Node T096: the T1's layout (S140 v6 base 0x26000, no external flash).
const T096: Layout = Layout {
    board: Board::HeltecT096,
    chip: NRF52840,
    files: em_backup::layout::T096_FILES,
    implemented: true,
};

/// The Seeed T1000-E: the XIAO nRF52840's SoftDevice (S140 7.3.0, app base 0x27000) without its
/// external flash.
const T1000E: Layout = Layout {
    board: Board::SeeedT1000e,
    chip: NRF52840,
    files: em_backup::layout::T1000E_FILES,
    implemented: true,
};

/// The Seeed SenseCAP Solar Node P1: the XIAO nRF52840's layout (S140 7.3.0, app base 0x27000)
/// with its external flash.
const SENSECAP_SOLAR: Layout = Layout {
    board: Board::SeeedSensecapSolar,
    chip: NRF52840,
    files: em_backup::layout::SENSECAP_SOLAR_FILES,
    implemented: true,
};

/// The Heltec Mesh Node T114: the T1's layout (S140 v6 base 0x26000, no external flash used).
const T114: Layout = Layout {
    board: Board::HeltecT114,
    chip: NRF52840,
    files: em_backup::layout::T114_FILES,
    implemented: true,
};

/// The Seeed Wio Tracker L1: the XIAO nRF52840's layout (S140 7.3.0, app base 0x27000) with its
/// external flash.
const WIO_TRACKER_L1: Layout = Layout {
    board: Board::SeeedWioTrackerL1,
    chip: NRF52840,
    files: em_backup::layout::WIO_TRACKER_L1_FILES,
    implemented: true,
};

/// The RAK WisMesh Tag: the RAK4631's layout (S140 v6 base 0x26000, no external flash).
const WISMESH_TAG: Layout = Layout {
    board: Board::RakWismeshTag,
    chip: NRF52840,
    files: em_backup::layout::WISMESH_TAG_FILES,
    implemented: true,
};

/// The Elecrow ThinkNode M3: the RAK4631's layout (S140 v6 base 0x26000, no external flash).
const THINKNODE_M3: Layout = Layout {
    board: Board::ElecrowThinkNodeM3,
    chip: NRF52840,
    files: em_backup::layout::THINKNODE_M3_FILES,
    implemented: true,
};

/// The Elecrow ThinkNode M1: the T-Echo's layout, external flash and all.
const THINKNODE_M1: Layout = Layout {
    board: Board::ElecrowThinkNodeM1,
    chip: NRF52840,
    files: em_backup::layout::THINKNODE_M1_FILES,
    implemented: true,
};

/// The LilyGo T-Echo Lite: the T1's layout (S140 v6 base 0x26000; its QSPI flash is not used).
const TECHO_LITE: Layout = Layout {
    board: Board::LilygoTechoLite,
    chip: NRF52840,
    files: em_backup::layout::TECHO_LITE_FILES,
    implemented: true,
};

/// The XIAO ESP32-S3 (8 MB flash). The bond store and `/lfs` sit where ZephCore keeps its
/// settings partition and `/lfs`, so an in-place upgrade keeps `/lfs`.
pub const XIAO_S3: Layout = Layout {
    board: Board::XiaoEsp32s3,
    chip: ESP32S3,
    files: em_backup::layout::XIAO_S3_FILES,
    implemented: true,
};

/// The RAK3112 (16 MB flash).
pub const RAK3112: Layout = Layout {
    board: Board::Rak3112,
    chip: ESP32S3,
    files: em_backup::layout::RAK3112_FILES,
    implemented: true,
};

/// The LilyGo T-Deck (16 MB flash): the RAK3112's partition table (ZephCore's 16 MB map), so
/// the same files at the same addresses, under its own board name.
pub const LILYGO_TDECK: Layout = Layout {
    board: Board::LilygoTdeck,
    chip: ESP32S3,
    files: em_backup::layout::LILYGO_TDECK_FILES,
    implemented: true,
};

/// The Heltec WiFi LoRa 32 V3 (8 MB flash): its own partition table, with the bond store and
/// `/lfs` where ZephCore's V3 keeps them (0x79C000, 0x7A0000), so an in-place upgrade keeps
/// `/lfs`. Its USB port is a CP2102 UART bridge, reached with `--port` (see `esp32s3::needs_port`).
pub const HELTEC_V3: Layout = Layout {
    board: Board::HeltecV3,
    chip: ESP32S3,
    files: em_backup::layout::HELTEC_V3_FILES,
    implemented: true,
};

/// The Heltec WiFi LoRa 32 V4 (16 MB flash): the RAK3112's partition table.
pub const HELTEC_V4: Layout = Layout {
    board: Board::HeltecV4,
    chip: ESP32S3,
    files: em_backup::layout::HELTEC_V4_FILES,
    implemented: true,
};

/// The Heltec WiFi LoRa 32 V4-R8 (16 MB flash): the RAK3112's partition table.
pub const HELTEC_V4R8: Layout = Layout {
    board: Board::HeltecV4R8,
    chip: ESP32S3,
    files: em_backup::layout::HELTEC_V4R8_FILES,
    implemented: true,
};

/// The LilyGo T-Beam 1W (16 MB flash): the RAK3112's partition table.
pub const LILYGO_TBEAM_1W: Layout = Layout {
    board: Board::LilygoTbeam1w,
    chip: ESP32S3,
    files: em_backup::layout::LILYGO_TBEAM_1W_FILES,
    implemented: true,
};

/// The B&Q Station G2 (16 MB flash): the RAK3112's partition table.
pub const STATION_G2: Layout = Layout {
    board: Board::StationG2,
    chip: ESP32S3,
    files: em_backup::layout::STATION_G2_FILES,
    implemented: true,
};

/// The LilyGo T-Beam Supreme (8 MB flash): the Heltec V3's partition table.
pub const LILYGO_TBEAM_SUPREME: Layout = Layout {
    board: Board::LilygoTbeamSupreme,
    chip: ESP32S3,
    files: em_backup::layout::LILYGO_TBEAM_SUPREME_FILES,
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
        Board::Rak4631 => &RAK4631,
        Board::LilygoTdeck => &LILYGO_TDECK,
        Board::HeltecT096 => &T096,
        Board::HeltecV3 => &HELTEC_V3,
        Board::HeltecV4 => &HELTEC_V4,
        Board::HeltecV4R8 => &HELTEC_V4R8,
        Board::SeeedSensecapSolar => &SENSECAP_SOLAR,
        Board::HeltecT114 => &T114,
        Board::SeeedWioTrackerL1 => &WIO_TRACKER_L1,
        Board::RakWismeshTag => &WISMESH_TAG,
        Board::ElecrowThinkNodeM3 => &THINKNODE_M3,
        Board::ElecrowThinkNodeM1 => &THINKNODE_M1,
        Board::LilygoTechoLite => &TECHO_LITE,
        Board::SeeedT1000e => &T1000E,
        Board::LilygoTbeam1w => &LILYGO_TBEAM_1W,
        Board::StationG2 => &STATION_G2,
        Board::LilygoTbeamSupreme => &LILYGO_TBEAM_SUPREME,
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
        for board in [
            Board::Xiao,
            Board::HeltecT1,
            Board::Rak3401,
            Board::Rak4631,
            Board::HeltecT096,
            Board::Techo,
            Board::ElecrowThinkNodeM1,
            Board::LilygoTechoLite,
        ] {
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
            let want = matches!(
                board,
                Board::Xiao | Board::Techo | Board::ElecrowThinkNodeM1
            )
            .then_some(Some(0x20_0000));
            assert_eq!(ext, want, "{board}");
            assert_eq!(l.file("stock.uf2").unwrap().size, None);
            assert_eq!(l.chip, "nRF52840");
        }
    }

    #[test]
    fn the_tables_are_em_backups() {
        // xtask's layouts and em-backup's (the web flasher's) must be one table.
        for b in Board::ALL {
            let (x, e) = (layout(b), em_backup::layout::layout(b.name()).unwrap());
            assert_eq!(
                (x.board.name(), x.chip, x.files),
                (e.board, e.chip, e.files)
            );
            assert!(x.files.iter().zip(e.files).all(|(a, b)| a == b));
        }
        assert_eq!(em_backup::layout::LAYOUTS.len(), Board::ALL.len());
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
        assert_eq!(at(&HELTEC_V3, "full.bin"), (0, 0x80_0000));
        assert_eq!(at(&HELTEC_V3, "lfs.bin"), (0x7A_0000, 0x6_0000));
        assert_eq!(at(&HELTEC_V3, "bond.bin"), (0x79_C000, 0x4000));
        for l in [&XIAO_S3, &RAK3112, &HELTEC_V3] {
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
        for (l, file) in [
            (&XIAO_S3, "xiao_esp32s3.csv"),
            (&RAK3112, "rak3112.csv"),
            (&LILYGO_TDECK, "lilygo_tdeck.csv"),
            (&HELTEC_V3, "heltec_v3.csv"),
            (&HELTEC_V4, "rak3112.csv"),
            (&HELTEC_V4R8, "rak3112.csv"),
            (&LILYGO_TBEAM_1W, "rak3112.csv"),
            (&STATION_G2, "rak3112.csv"),
            (&LILYGO_TBEAM_SUPREME, "heltec_v3.csv"),
        ] {
            let text = std::fs::read_to_string(dir.join(file)).unwrap();
            check(l, &text);
        }
        // The two 8 MB tables refuse each other's layout: the V3's windows are ZephCore's V3
        // map, the XIAO's ZephCore's XIAO map.
        let v3 = std::fs::read_to_string(dir.join("heltec_v3.csv")).unwrap();
        let xiao = std::fs::read_to_string(dir.join("xiao_esp32s3.csv")).unwrap();
        assert!(check_csv(&XIAO_S3, &v3).is_err());
        assert!(check_csv(&HELTEC_V3, &xiao).is_err());
    }

    #[test]
    fn the_firmware_tables_put_otadata_where_flash_may_blank_it() {
        // `flash` blanks the `otadata` row of the table it flashes, if the row is inside the data
        // area below the slots and does not touch the bond store or /lfs.
        use super::super::esp32s3::espflash::OTADATA_AREA;
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../fw-esp/partitions");
        for (l, file) in [
            (&XIAO_S3, "xiao_esp32s3.csv"),
            (&RAK3112, "rak3112.csv"),
            (&LILYGO_TDECK, "lilygo_tdeck.csv"),
            (&HELTEC_V3, "heltec_v3.csv"),
        ] {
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
