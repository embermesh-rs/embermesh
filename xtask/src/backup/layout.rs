//! What each board keeps in its flash, and which files a backup of it holds.
//!
//! The windows are fixed per board. A manifest, a backup and a restore all take their file names
//! and sizes from here, so a restore can never reach outside them (and never UICR).

use crate::table::Board;

/// Where a file's bytes live.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Space {
    /// The nRF54L15 RRAM.
    Rram,
    /// The internal flash of an nRF52840.
    Flash,
    /// The external QSPI flash.
    Qspi,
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

/// The layout of `board`.
pub const fn layout(board: Board) -> &'static Layout {
    match board {
        Board::Xiao => &XIAO52,
        Board::HeltecT1 => &T1,
        Board::Rak3401 => &RAK,
        Board::Techo => &TECHO,
        Board::Xiao54 => &XIAO54,
    }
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
}
