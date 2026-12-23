//! What each board keeps in its flash, and which files a backup of it holds.
//!
//! The windows are fixed per board. A manifest, a backup and a restore all take their file names
//! and sizes from here, so a restore can never reach outside them (and never UICR).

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
    /// Exact size in bytes; `None`: any size (up to [`MAX_STOCK`]).
    pub size: Option<u32>,
}

/// The chip name of the nRF54L15 boards, in `board.txt`.
pub const NRF54L15: &str = "nRF54L15";
/// The chip name of the nRF52840 boards.
pub const NRF52840: &str = "nRF52840";
/// The chip name of the ESP32-S3 boards, in `board.txt`.
pub const ESP32S3: &str = "ESP32-S3";

/// The most bytes a file of unspecified size (a `stock.*` image) may have in an archive.
pub const MAX_STOCK: u32 = 16 * 1024 * 1024;

/// The backup layout of one board.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Layout {
    /// The board name (`xiao-nrf52840`, ...).
    pub board: &'static str,
    /// The chip name as written in `board.txt`.
    pub chip: &'static str,
    /// The files a manifest may list, apart from `board.txt`.
    pub files: &'static [FileSpec],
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

/// Files of the XIAO nRF54L15 and the LR2021 carrier.
pub const XIAO54_FILES: &[FileSpec] = &[
    spec("lfs.bin", Space::Rram, 0x14E000, 0x17000),
    spec("bond.bin", Space::Rram, 0x14A000, 0x4000),
    spec("full.bin", Space::Rram, 0x0, 0x165000),
    stock("stock.hex"),
];
/// Files of the XIAO nRF52840.
pub const XIAO52_FILES: &[FileSpec] = &[
    spec("lfs.bin", Space::Flash, LFS52, LFS52_LEN),
    spec("bond.bin", Space::Flash, BOND52, BOND52_LEN),
    spec("app.bin", Space::Flash, 0x27000, BOND52 - 0x27000),
    spec("ext.bin", Space::Qspi, 0, EXT_LEN),
    stock("stock.uf2"),
];
/// Files of the Heltec T1.
pub const T1_FILES: &[FileSpec] = &[
    spec("lfs.bin", Space::Flash, LFS52, LFS52_LEN),
    spec("bond.bin", Space::Flash, BOND52, BOND52_LEN),
    spec("app.bin", Space::Flash, 0x26000, BOND52 - 0x26000),
    stock("stock.uf2"),
];
/// Files of the RAK3401 1 W.
pub const RAK_FILES: &[FileSpec] = T1_FILES;
/// Files of the RAK4631 WisBlock core: the RAK3401's (S140 v6 base 0x26000, no external flash).
pub const RAK4631_FILES: &[FileSpec] = RAK_FILES;
/// Files of the Heltec Mesh Node T096: the T1's (S140 v6 base 0x26000, no external flash).
pub const T096_FILES: &[FileSpec] = T1_FILES;
/// Files of the Seeed T1000-E: the XIAO nRF52840's flash map (S140 7.3.0, app base 0x27000) without
/// its external flash.
pub const T1000E_FILES: &[FileSpec] = &[
    spec("lfs.bin", Space::Flash, LFS52, LFS52_LEN),
    spec("bond.bin", Space::Flash, BOND52, BOND52_LEN),
    spec("app.bin", Space::Flash, 0x27000, BOND52 - 0x27000),
    stock("stock.uf2"),
];
/// Files of the Seeed SenseCAP Solar Node P1: the XIAO nRF52840's, external flash and all (S140
/// 7.3.0, app base 0x27000, the same P25Q16H on the same pins).
pub const SENSECAP_SOLAR_FILES: &[FileSpec] = XIAO52_FILES;
/// Files of the Heltec Mesh Node T114: the T1's (S140 v6 base 0x26000; its QSPI flash is not
/// used).
pub const T114_FILES: &[FileSpec] = T1_FILES;
/// Files of the Seeed Wio Tracker L1: the XIAO nRF52840's, external flash and all (S140 7.3.0, app
/// base 0x27000, the same P25Q16H).
pub const WIO_TRACKER_L1_FILES: &[FileSpec] = XIAO52_FILES;
/// Files of the RAK WisMesh Tag: the RAK4631's (S140 v6 base 0x26000, no external flash).
pub const WISMESH_TAG_FILES: &[FileSpec] = RAK4631_FILES;
/// Files of the Elecrow ThinkNode M3: the RAK4631's (S140 v6 base 0x26000, no external flash).
pub const THINKNODE_M3_FILES: &[FileSpec] = RAK4631_FILES;
/// Files of the LilyGo T-Echo.
pub const TECHO_FILES: &[FileSpec] = &[
    spec("lfs.bin", Space::Flash, LFS52, LFS52_LEN),
    spec("bond.bin", Space::Flash, BOND52, BOND52_LEN),
    spec("app.bin", Space::Flash, 0x26000, BOND52 - 0x26000),
    spec("ext.bin", Space::Qspi, 0, EXT_LEN),
    stock("stock.uf2"),
];
/// Files of the Elecrow ThinkNode M1: the T-Echo's, external flash and all (S140 v6 base 0x26000,
/// the same 2 MB flash on the same pins).
pub const THINKNODE_M1_FILES: &[FileSpec] = TECHO_FILES;
/// Files of the LilyGo T-Echo Lite: the T1's (S140 v6 base 0x26000; its QSPI flash is not used).
pub const TECHO_LITE_FILES: &[FileSpec] = T1_FILES;
/// Files of the XIAO ESP32-S3 (8 MB flash). The bond store and `/lfs` sit where ZephCore keeps
/// its settings partition and `/lfs`.
pub const XIAO_S3_FILES: &[FileSpec] = &[
    spec("lfs.bin", Space::EspFlash, 0x3A_0000, 0x6_0000),
    spec("bond.bin", Space::EspFlash, 0x39_C000, 0x4000),
    spec("full.bin", Space::EspFlash, 0x0, 0x80_0000),
];
/// Files of the RAK3112 (16 MB flash).
pub const RAK3112_FILES: &[FileSpec] = &[
    spec("lfs.bin", Space::EspFlash, 0xFA_0000, 0x6_0000),
    spec("bond.bin", Space::EspFlash, 0xF9_C000, 0x4000),
    spec("full.bin", Space::EspFlash, 0x0, 0x100_0000),
];

/// Files of the LilyGo T-Deck: the RAK3112's (the same 16 MB partition table).
pub const LILYGO_TDECK_FILES: &[FileSpec] = RAK3112_FILES;

/// Files of the Heltec WiFi LoRa 32 V3 (8 MB flash). The bond store and `/lfs` sit where ZephCore's
/// V3 keeps its settings partition and `/lfs`, at the top of the flash (not the XIAO's windows).
pub const HELTEC_V3_FILES: &[FileSpec] = &[
    spec("lfs.bin", Space::EspFlash, 0x7A_0000, 0x6_0000),
    spec("bond.bin", Space::EspFlash, 0x79_C000, 0x4000),
    spec("full.bin", Space::EspFlash, 0x0, 0x80_0000),
];
/// Files of the Heltec WiFi LoRa 32 V4 (16 MB flash): the RAK3112's.
pub const HELTEC_V4_FILES: &[FileSpec] = RAK3112_FILES;
/// Files of the Heltec WiFi LoRa 32 V4-R8 (16 MB flash): the RAK3112's.
pub const HELTEC_V4R8_FILES: &[FileSpec] = RAK3112_FILES;
/// Files of the LilyGo T-Beam 1W (16 MB flash): the RAK3112's.
pub const LILYGO_TBEAM_1W_FILES: &[FileSpec] = RAK3112_FILES;

/// Files of the B&Q Station G2 (16 MB flash): the RAK3112's.
pub const STATION_G2_FILES: &[FileSpec] = RAK3112_FILES;
/// Files of the LilyGo T-Beam Supreme (8 MB flash): the Heltec V3's.
pub const LILYGO_TBEAM_SUPREME_FILES: &[FileSpec] = HELTEC_V3_FILES;

/// Every board, in the order of `xtask`'s `Board::ALL`.
pub static LAYOUTS: [Layout; 25] = [
    Layout {
        board: "xiao-nrf52840",
        chip: NRF52840,
        files: XIAO52_FILES,
    },
    Layout {
        board: "heltec-t1",
        chip: NRF52840,
        files: T1_FILES,
    },
    Layout {
        board: "rak3401-1w",
        chip: NRF52840,
        files: RAK_FILES,
    },
    Layout {
        board: "lilygo-techo",
        chip: NRF52840,
        files: TECHO_FILES,
    },
    Layout {
        board: "xiao-nrf54l15",
        chip: NRF54L15,
        files: XIAO54_FILES,
    },
    Layout {
        board: "ablabs-xiao-nrf54l15-lr2021",
        chip: NRF54L15,
        files: XIAO54_FILES,
    },
    Layout {
        board: "xiao-esp32s3",
        chip: ESP32S3,
        files: XIAO_S3_FILES,
    },
    Layout {
        board: "rak3112",
        chip: ESP32S3,
        files: RAK3112_FILES,
    },
    Layout {
        board: "rak4631",
        chip: NRF52840,
        files: RAK4631_FILES,
    },
    Layout {
        board: "lilygo-tdeck",
        chip: ESP32S3,
        files: LILYGO_TDECK_FILES,
    },
    Layout {
        board: "heltec-t096",
        chip: NRF52840,
        files: T096_FILES,
    },
    Layout {
        board: "heltec-v3",
        chip: ESP32S3,
        files: HELTEC_V3_FILES,
    },
    Layout {
        board: "heltec-v4",
        chip: ESP32S3,
        files: HELTEC_V4_FILES,
    },
    Layout {
        board: "heltec-v4r8",
        chip: ESP32S3,
        files: HELTEC_V4R8_FILES,
    },
    Layout {
        board: "seeed-t1000e",
        chip: NRF52840,
        files: T1000E_FILES,
    },
    Layout {
        board: "lilygo-tbeam-1w",
        chip: ESP32S3,
        files: LILYGO_TBEAM_1W_FILES,
    },
    Layout {
        board: "seeed-sensecap-solar",
        chip: NRF52840,
        files: SENSECAP_SOLAR_FILES,
    },
    Layout {
        board: "heltec-t114",
        chip: NRF52840,
        files: T114_FILES,
    },
    Layout {
        board: "seeed-wio-tracker-l1",
        chip: NRF52840,
        files: WIO_TRACKER_L1_FILES,
    },
    Layout {
        board: "rak-wismesh-tag",
        chip: NRF52840,
        files: WISMESH_TAG_FILES,
    },
    Layout {
        board: "station-g2",
        chip: ESP32S3,
        files: STATION_G2_FILES,
    },
    Layout {
        board: "lilygo-tbeam-supreme",
        chip: ESP32S3,
        files: LILYGO_TBEAM_SUPREME_FILES,
    },
    Layout {
        board: "elecrow-thinknode-m3",
        chip: NRF52840,
        files: THINKNODE_M3_FILES,
    },
    Layout {
        board: "elecrow-thinknode-m1",
        chip: NRF52840,
        files: THINKNODE_M1_FILES,
    },
    Layout {
        board: "lilygo-techo-lite",
        chip: NRF52840,
        files: TECHO_LITE_FILES,
    },
];

/// The layout of the board called `name`, if there is one.
pub fn layout(name: &str) -> Option<&'static Layout> {
    LAYOUTS.iter().find(|l| l.board == name)
}

/// The first address of an nRF52840 board's app (`app.bin`), if the board has one.
pub fn app_window(name: &str) -> Option<&'static FileSpec> {
    layout(name).and_then(|l| l.file("app.bin"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lookup() {
        assert_eq!(layout("xiao-esp32s3").unwrap().chip, ESP32S3);
        assert!(layout("").is_none());
        assert!(layout("xiao").is_none());
        assert!(layout("../rak3112").is_none());
        assert!(app_window("rak3112").is_none());
        assert_eq!(app_window("heltec-t1").unwrap().addr, 0x26000);
        // The RAK4631 has the RAK3401's layout.
        assert_eq!(app_window("rak4631"), app_window("rak3401-1w"));
        assert_eq!(
            layout("rak4631").unwrap().files,
            layout("rak3401-1w").unwrap().files
        );
        assert!(layout("rak").is_none());
        // The T096 has the T1's layout; its short alias is not a layout name.
        assert_eq!(app_window("heltec-t096"), app_window("heltec-t1"));
        assert_eq!(
            layout("heltec-t096").unwrap().files,
            layout("heltec-t1").unwrap().files
        );
        assert!(layout("t096").is_none());
        // The T1000-E has the XIAO nRF52840's app window, without its external flash; its alias
        // is not a layout name.
        assert_eq!(app_window("seeed-t1000e"), app_window("xiao-nrf52840"));
        assert_eq!(app_window("seeed-t1000e").unwrap().addr, 0x27000);
        let t1000e = layout("seeed-t1000e").unwrap();
        assert_eq!(t1000e.chip, NRF52840);
        assert!(t1000e.file("ext.bin").is_none());
        assert_eq!(
            t1000e.file("bond.bin"),
            layout("xiao-nrf52840").unwrap().file("bond.bin")
        );
        assert!(layout("t1000e").is_none());
        // The SenseCAP Solar Node has the XIAO nRF52840's layout, external flash included.
        assert_eq!(
            layout("seeed-sensecap-solar").unwrap().files,
            layout("xiao-nrf52840").unwrap().files
        );
        assert!(
            layout("seeed-sensecap-solar")
                .unwrap()
                .file("ext.bin")
                .is_some()
        );
        assert!(layout("solar-p1").is_none());
        // The T114 has the T1's layout, without external flash.
        assert_eq!(app_window("heltec-t114"), app_window("heltec-t1"));
        assert_eq!(
            layout("heltec-t114").unwrap().files,
            layout("heltec-t1").unwrap().files
        );
        assert!(layout("t114").is_none());
        // The Wio Tracker L1 has the XIAO nRF52840's layout, the WisMesh Tag the RAK4631's.
        assert_eq!(
            layout("seeed-wio-tracker-l1").unwrap().files,
            layout("xiao-nrf52840").unwrap().files
        );
        assert_eq!(app_window("seeed-wio-tracker-l1").unwrap().addr, 0x27000);
        assert_eq!(
            layout("rak-wismesh-tag").unwrap().files,
            layout("rak4631").unwrap().files
        );
        assert_eq!(app_window("rak-wismesh-tag").unwrap().addr, 0x26000);
        assert!(layout("rak-wismesh-tag").unwrap().file("ext.bin").is_none());
        assert!(layout("wio-l1").is_none());
        assert!(layout("wismesh-tag").is_none());
        // The ThinkNode M3 has the RAK4631's layout.
        assert_eq!(
            layout("elecrow-thinknode-m3").unwrap().files,
            layout("rak4631").unwrap().files
        );
        assert_eq!(app_window("elecrow-thinknode-m3").unwrap().addr, 0x26000);
        assert!(layout("m3").is_none());
        // The ThinkNode M1 has the T-Echo's layout with its external flash, the T-Echo Lite the
        // T1's without one.
        let m1 = layout("elecrow-thinknode-m1").unwrap();
        assert_eq!(m1.files, layout("lilygo-techo").unwrap().files);
        assert!(m1.file("ext.bin").is_some());
        let lite = layout("lilygo-techo-lite").unwrap();
        assert_eq!(lite.files, layout("heltec-t1").unwrap().files);
        assert!(lite.file("ext.bin").is_none());
        for b in [m1, lite] {
            assert_eq!(
                (b.chip, app_window(b.board).unwrap().addr),
                (NRF52840, 0x26000)
            );
        }
        assert!(layout("m1").is_none() && layout("techo-lite").is_none());
        // The Heltec V3 has its own windows (ZephCore's V3 map), the V4 and V4-R8 the RAK3112's
        // partition table.
        let v3 = layout("heltec-v3").unwrap();
        assert_eq!(v3.files, HELTEC_V3_FILES);
        assert_ne!(v3.files, XIAO_S3_FILES);
        assert_eq!(v3.file("bond.bin").unwrap().addr, 0x79_C000);
        assert_eq!(v3.file("lfs.bin").unwrap().addr, 0x7A_0000);
        assert_eq!(
            v3.file("full.bin").unwrap().size,
            layout("xiao-esp32s3")
                .unwrap()
                .file("full.bin")
                .unwrap()
                .size
        );
        for b in ["heltec-v4", "heltec-v4r8", "lilygo-tbeam-1w", "station-g2"] {
            assert_eq!(layout(b).unwrap().files, RAK3112_FILES, "{b}");
            assert_eq!(layout(b).unwrap().chip, ESP32S3, "{b}");
        }
        assert!(layout("hv3").is_none() && layout("hv4r8").is_none());
        assert!(layout("tbeam1w").is_none());
        assert_eq!(
            layout("lilygo-tbeam-supreme").unwrap().files,
            HELTEC_V3_FILES
        );
        assert!(layout("g2").is_none() && layout("tbeams3").is_none());
    }

    #[test]
    fn windows_stay_inside_the_chip_and_off_uicr() {
        for l in &LAYOUTS {
            assert!(l.file("lfs.bin").is_some(), "{}", l.board);
            let mut names: alloc::vec::Vec<_> = l.files.iter().map(|f| f.name).collect();
            names.sort_unstable();
            names.dedup();
            assert_eq!(names.len(), l.files.len(), "{}", l.board);
            for f in l.regions() {
                let end = f.addr.checked_add(f.size.unwrap()).unwrap();
                match l.chip {
                    NRF54L15 => assert!(end < 0x00FF_D000, "{}", l.board),
                    NRF52840 if f.space == Space::Flash => assert!(end <= 0xF4000),
                    _ => {}
                }
            }
        }
    }
}
