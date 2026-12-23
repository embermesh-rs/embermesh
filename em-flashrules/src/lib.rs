//! The rules for flashing a foreign firmware image (one not built by this project, such as a
//! MeshCore release file) to an EmberMesh board.
//!
//! [`check`] takes a board, the image bytes and optional facts read from the node, and returns a
//! [`Verdict`]: the detected [`Format`], a write [`Plan`] when the image may be flashed, the
//! confirmations the user must give, and warnings and refusals, each with a stable [`Code`].
//!
//! The crate does no I/O. The image is untrusted input: every offset and length is bounded before
//! it is used, all arithmetic is checked, and [`check`] never panics. Finding details carry
//! offsets and sizes only, never image or flash content.
//!
//! The format is detected from the content, not the file name:
//!
//! - `PK\x03\x04`: a DFU `.zip` package (refused, the `.uf2` of the same release is the file);
//! - the UF2 magic: a UF2 file;
//! - `0xE9`: an ESP-IDF image, merged (bootloader, partition table and app, written from 0) or
//!   an app alone (written to an app slot of the node's own partition table);
//! - `\x7fELF`: an ELF file;
//! - `:`: Intel HEX;
//! - a Cortex-M vector table (stack pointer in RAM, odd reset vector inside the board's app
//!   area): a raw binary.

#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

#[cfg(test)]
extern crate std;

mod bytes;
mod elf;
mod esp;
mod ihex;
mod psram;
mod sha256;
mod uf2;

pub use esp::{
    AppBoard, BoardGate, ESP_APP_HEAD_LEN, EspReleaseLayout, TableKind, esp_app_board,
    esp_board_gate, esp_release_layout, esp_table_kind,
};
pub use psram::{
    ESP32S3_EFUSE_BLOCK1_WORD4, ESP32S3_EFUSE_BLOCK1_WORD5, EmbeddedPsram, PsramCheck,
    esp_psram_check, expected_psram, psram_board, psram_twin,
};

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::fmt;

/// The largest image [`check`] looks at, in bytes. Anything longer is refused with
/// [`Code::TooBig`] before it is parsed: three times the largest flash here (16 MiB), the most
/// an Intel HEX file of a full flash can take. It bounds the memory and time of a check.
pub const MAX_IMAGE_LEN: usize = 48 * 1024 * 1024;

/// The most separate address spans an Intel HEX or ELF image may have. Real images have a few;
/// the bound keeps a hostile file from building a huge plan.
pub const MAX_SPANS: usize = 65_536;

/// A chip family.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Chip {
    /// Espressif ESP32-S3.
    Esp32s3,
    /// Nordic nRF52840.
    Nrf52840,
    /// Nordic nRF54L15.
    Nrf54l15,
}

impl Chip {
    /// The chip name, as xtask writes it in `board.txt`.
    pub const fn as_str(self) -> &'static str {
        match self {
            Chip::Esp32s3 => "ESP32-S3",
            Chip::Nrf52840 => "nRF52840",
            Chip::Nrf54l15 => "nRF54L15",
        }
    }
}

impl fmt::Display for Chip {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A range of flash addresses, `[addr, addr + len)`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Region {
    /// First address.
    pub addr: u32,
    /// Length in bytes.
    pub len: u32,
}

impl Region {
    /// The region `[addr, addr + len)`.
    pub const fn new(addr: u32, len: u32) -> Region {
        Region { addr, len }
    }

    /// The end address (exclusive). It is a `u64` because `addr + len` may not fit a `u32`.
    pub const fn end(&self) -> u64 {
        self.addr as u64 + self.len as u64
    }

    /// Whether the two regions share at least one byte.
    pub const fn overlaps(&self, other: &Region) -> bool {
        self.len != 0
            && other.len != 0
            && (self.addr as u64) < other.end()
            && (other.addr as u64) < self.end()
    }

    /// Whether every byte of `inner` lies inside this region. An empty `inner` is inside when its
    /// address is.
    pub const fn contains(&self, inner: &Region) -> bool {
        inner.addr >= self.addr && inner.end() <= self.end()
    }
}

impl fmt::Display for Region {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:#x}..{:#x}", self.addr, self.end())
    }
}

/// What the rules need to know about a board.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct BoardSpec {
    /// The canonical board name of `cargo xtask`, for example `xiao-nrf52840`.
    pub name: &'static str,
    /// The short alias of `cargo xtask`, for example `xiao`.
    pub alias: &'static str,
    /// The chip.
    pub chip: Chip,
    /// Size of the internal flash (nRF) or of the SPI flash (ESP32-S3), in bytes.
    pub flash_size: u32,
    /// Where a foreign image may write: on nRF52840 the app area `[base, 0xD0000)` above the
    /// SoftDevice and below the bond store, on nRF54L15 `[0, 0x14A000)` below the bond store, on
    /// ESP32-S3 the whole flash (the partition table decides there).
    pub app: Region,
    /// EmberMesh's data windows on this board: the bond store, then `/lfs`.
    pub data: &'static [Region],
    /// The external QSPI flash (2 MiB, on the XIAO nRF52840, the T-Echo, the ThinkNode M1, the
    /// SenseCAP Solar Node and the Wio Tracker L1), which holds `/ext`;
    /// `None` on boards without one. The addresses are in the part's own space, from 0.
    pub ext: Option<Region>,
    /// ESP32-S3 boards that share a partition table with another board, and the Heltec V3: the
    /// start of the project name in the app descriptor of this board's images,
    /// `embermesh-<alias>-`, for example `embermesh-tdeck-`. `None` for a board whose images
    /// carry no board marker.
    pub marker_prefix: Option<&'static str>,
}

/// nRF52840: the bond store, below `/lfs`.
const NRF52_DATA: &[Region] = &[
    Region::new(0xD_0000, 0x4000),
    Region::new(0xD_4000, 0x2_0000),
];
/// nRF52840: the end of the app area, where the bond store starts.
const NRF52_APP_END: u32 = 0xD_0000;
const NRF52_FLASH: u32 = 0x10_0000;
/// nRF54L15: the bond store and `/lfs` in RRAM.
const NRF54_DATA: &[Region] = &[
    Region::new(0x14_A000, 0x4000),
    Region::new(0x14_E000, 0x1_7000),
];
/// nRF54L15 RRAM: 1524 KiB.
const NRF54_FLASH: u32 = 0x17_D000;
const NRF54_APP: Region = Region::new(0, 0x14_A000);
/// The QSPI flash of the XIAO nRF52840, the T-Echo, the SenseCAP Solar Node and the Wio Tracker L1:
/// 2 MiB (`CAPACITY` in
/// `fw-nrf/src/chip/nrf52/qspi.rs`, `EXT_LEN` in `xtask/src/backup/layout.rs`).
const EXT_QSPI: Region = Region::new(0, 0x20_0000);

const fn nrf52(name: &'static str, alias: &'static str, base: u32) -> BoardSpec {
    BoardSpec {
        name,
        alias,
        chip: Chip::Nrf52840,
        flash_size: NRF52_FLASH,
        app: Region::new(base, NRF52_APP_END - base),
        data: NRF52_DATA,
        ext: None,
        marker_prefix: None,
    }
}

const fn nrf54(name: &'static str, alias: &'static str) -> BoardSpec {
    BoardSpec {
        name,
        alias,
        chip: Chip::Nrf54l15,
        flash_size: NRF54_FLASH,
        app: NRF54_APP,
        data: NRF54_DATA,
        ext: None,
        marker_prefix: None,
    }
}

/// Every board `cargo xtask` knows, in its table order. The app bases follow
/// `xtask/src/table.rs` and the data windows `xtask/src/backup/layout.rs`.
pub const BOARDS: &[BoardSpec] = &[
    // SoftDevice S140 7.3.0: the app starts at 0x27000.
    BoardSpec {
        ext: Some(EXT_QSPI),
        ..nrf52("xiao-nrf52840", "xiao", 0x2_7000)
    },
    // SoftDevice S140 6.1.1: the app starts at 0x26000.
    nrf52("heltec-t1", "t1", 0x2_6000),
    nrf52("rak3401-1w", "rak", 0x2_6000),
    BoardSpec {
        ext: Some(EXT_QSPI),
        ..nrf52("lilygo-techo", "techo", 0x2_6000)
    },
    nrf54("xiao-nrf54l15", "xiao54"),
    nrf54("ablabs-xiao-nrf54l15-lr2021", "xiao54lr"),
    BoardSpec {
        name: "xiao-esp32s3",
        alias: "xiaos3",
        chip: Chip::Esp32s3,
        flash_size: 0x80_0000,
        app: Region::new(0, 0x80_0000),
        data: &[
            Region::new(0x39_C000, 0x4000),
            Region::new(0x3A_0000, 0x6_0000),
        ],
        ext: None,
        marker_prefix: None,
    },
    BoardSpec {
        name: "rak3112",
        alias: "rak3112",
        chip: Chip::Esp32s3,
        flash_size: 0x100_0000,
        app: Region::new(0, 0x100_0000),
        data: &[
            Region::new(0xF9_C000, 0x4000),
            Region::new(0xFA_0000, 0x6_0000),
        ],
        ext: None,
        marker_prefix: None,
    },
    // The RAK4631 WisBlock core: the RAK3401's layout. No short alias: `rak` is the RAK3401's.
    nrf52("rak4631", "rak4631", 0x2_6000),
    // The LilyGo T-Deck: the RAK3112's 16 MB partition table.
    BoardSpec {
        name: "lilygo-tdeck",
        alias: "tdeck",
        chip: Chip::Esp32s3,
        flash_size: 0x100_0000,
        app: Region::new(0, 0x100_0000),
        data: &[
            Region::new(0xF9_C000, 0x4000),
            Region::new(0xFA_0000, 0x6_0000),
        ],
        ext: None,
        marker_prefix: Some("embermesh-tdeck-"),
    },
    // The Heltec Mesh Node T096: the T1's layout (S140 6.1.1, app at 0x26000, no external flash).
    nrf52("heltec-t096", "t096", 0x2_6000),
    // The Heltec WiFi LoRa 32 V3: its own 8 MB partition table, with the bond store and `/lfs`
    // where ZephCore's V3 keeps them (the top of the flash, not the XIAO's windows). Its images
    // still carry a marker, so an image for another board is refused on a V3 node.
    BoardSpec {
        name: "heltec-v3",
        alias: "hv3",
        chip: Chip::Esp32s3,
        flash_size: 0x80_0000,
        app: Region::new(0, 0x80_0000),
        data: &[
            Region::new(0x79_C000, 0x4000),
            Region::new(0x7A_0000, 0x6_0000),
        ],
        ext: None,
        marker_prefix: Some("embermesh-hv3-"),
    },
    // The Heltec WiFi LoRa 32 V4 and V4-R8: the RAK3112's 16 MB partition table, marked like the
    // T-Deck's. The two have another pin map, so each refuses the other's images.
    BoardSpec {
        name: "heltec-v4",
        alias: "hv4",
        chip: Chip::Esp32s3,
        flash_size: 0x100_0000,
        app: Region::new(0, 0x100_0000),
        data: &[
            Region::new(0xF9_C000, 0x4000),
            Region::new(0xFA_0000, 0x6_0000),
        ],
        ext: None,
        marker_prefix: Some("embermesh-hv4-"),
    },
    BoardSpec {
        name: "heltec-v4r8",
        alias: "hv4r8",
        chip: Chip::Esp32s3,
        flash_size: 0x100_0000,
        app: Region::new(0, 0x100_0000),
        data: &[
            Region::new(0xF9_C000, 0x4000),
            Region::new(0xFA_0000, 0x6_0000),
        ],
        ext: None,
        marker_prefix: Some("embermesh-hv4r8-"),
    },
    // The Seeed T1000-E: the XIAO nRF52840's app base (S140 7.3.0, 0x27000), no external flash.
    nrf52("seeed-t1000e", "t1000e", 0x2_7000),
    // The LilyGo T-Beam 1W: the RAK3112's 16 MB partition table, marked like the T-Deck's (its
    // radio power, LNA and fan pins are other boards' radio or LED pins).
    BoardSpec {
        name: "lilygo-tbeam-1w",
        alias: "tbeam1w",
        chip: Chip::Esp32s3,
        flash_size: 0x100_0000,
        app: Region::new(0, 0x100_0000),
        data: &[
            Region::new(0xF9_C000, 0x4000),
            Region::new(0xFA_0000, 0x6_0000),
        ],
        ext: None,
        marker_prefix: Some("embermesh-tbeam1w-"),
    },
    // The Seeed SenseCAP Solar Node P1: the XIAO nRF52840's layout (S140 7.3.0, app at 0x27000)
    // and its external flash (the same P25Q16H, where ZephCore keeps `/ext`).
    BoardSpec {
        ext: Some(EXT_QSPI),
        ..nrf52("seeed-sensecap-solar", "solar-p1", 0x2_7000)
    },
    // The Heltec Mesh Node T114: the T1's layout (S140 6.1.1, app at 0x26000; its QSPI flash is
    // not used).
    nrf52("heltec-t114", "t114", 0x2_6000),
    // The Seeed Wio Tracker L1: the XIAO nRF52840's layout (S140 7.3.0, app at 0x27000) and its
    // external flash (the same P25Q16H, where ZephCore keeps `/ext`).
    BoardSpec {
        ext: Some(EXT_QSPI),
        ..nrf52("seeed-wio-tracker-l1", "wio-l1", 0x2_7000)
    },
    // The RAK WisMesh Tag: the RAK4631's layout (S140 6.1.1, app at 0x26000).
    nrf52("rak-wismesh-tag", "wismesh-tag", 0x2_6000),
    // The B&Q Station G2: the RAK3112's 16 MB partition table, marked like the T-Deck's (another
    // board's image drives its PA wrongly).
    BoardSpec {
        name: "station-g2",
        alias: "g2",
        chip: Chip::Esp32s3,
        flash_size: 0x100_0000,
        app: Region::new(0, 0x100_0000),
        data: &[
            Region::new(0xF9_C000, 0x4000),
            Region::new(0xFA_0000, 0x6_0000),
        ],
        ext: None,
        marker_prefix: Some("embermesh-g2-"),
    },
    // The LilyGo T-Beam Supreme: the Heltec V3's 8 MB partition table, and a marker of its own
    // (the two chips read the same in the eFuse).
    BoardSpec {
        name: "lilygo-tbeam-supreme",
        alias: "tbeams3",
        chip: Chip::Esp32s3,
        flash_size: 0x80_0000,
        app: Region::new(0, 0x80_0000),
        data: &[
            Region::new(0x79_C000, 0x4000),
            Region::new(0x7A_0000, 0x6_0000),
        ],
        ext: None,
        marker_prefix: Some("embermesh-tbeams3-"),
    },
    // The Elecrow ThinkNode M3: the RAK4631's layout (S140 6.1.1, app at 0x26000).
    nrf52("elecrow-thinknode-m3", "m3", 0x2_6000),
    // The Elecrow ThinkNode M1: the T-Echo's layout (S140 6.1.1, app at 0x26000) and external
    // flash.
    BoardSpec {
        ext: Some(EXT_QSPI),
        ..nrf52("elecrow-thinknode-m1", "m1", 0x2_6000)
    },
    // The LilyGo T-Echo Lite: the T1's layout (S140 6.1.1, app at 0x26000; its QSPI flash is not
    // used).
    nrf52("lilygo-techo-lite", "techo-lite", 0x2_6000),
];

/// The board with canonical name or alias `name`.
pub fn board(name: &str) -> Option<&'static BoardSpec> {
    BOARDS.iter().find(|b| b.name == name || b.alias == name)
}

/// Facts read from the node before the image is judged. Each is optional: [`check`] asks for a
/// missing fact it needs through [`Verdict::needs_node_table`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NodeFacts<'a> {
    /// ESP32-S3: the node's partition table, the 0x1000 bytes at 0x8000.
    pub esp_table: Option<&'a [u8]>,
}

/// The format of an image.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Format {
    /// ESP-IDF merged image: bootloader at 0, partition table at 0x8000, the app in its slot.
    EspMerged,
    /// ESP-IDF app image alone, for an app slot.
    EspApp,
    /// UF2 file.
    Uf2,
    /// Intel HEX file.
    IntelHex,
    /// ELF file.
    Elf,
    /// Raw binary from address 0, starting with a Cortex-M vector table.
    RawBin,
}

impl Format {
    /// A short name for messages.
    pub const fn as_str(self) -> &'static str {
        match self {
            Format::EspMerged => "ESP-IDF merged image",
            Format::EspApp => "ESP-IDF app image",
            Format::Uf2 => "UF2",
            Format::IntelHex => "Intel HEX",
            Format::Elf => "ELF",
            Format::RawBin => "raw binary",
        }
    }
}

impl fmt::Display for Format {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One step of a write plan, in order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Step {
    /// Write `image[from..from + len]` to flash at `addr`.
    WriteBytes {
        /// Flash address.
        addr: u32,
        /// Offset into the image.
        from: u32,
        /// Bytes to write.
        len: u32,
    },
    /// Erase the ESP-IDF `otadata` partition, so the bootloader starts the first app slot.
    EraseOtadata {
        /// Flash address of the partition.
        addr: u32,
        /// Its length.
        len: u32,
    },
    /// Download the whole image in its own format; it writes only inside `spans`.
    Program {
        /// The format the downloader reads.
        format: Format,
        /// The flash the image covers.
        spans: Vec<Region>,
    },
}

/// How to write an image that the rules accept.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Plan {
    /// The image format.
    pub format: Format,
    /// The steps, in order.
    pub steps: Vec<Step>,
    /// Every flash range the steps write or erase.
    pub touches: Vec<Region>,
}

/// A confirmation the user must give before the plan runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Confirm {
    /// The image replaces the ESP32-S3 bootloader and partition table (`--replace-bootloader`).
    ReplaceBootloader,
    /// The image does not say which board it was built for ([`Code::BoardNotInImage`]): the user
    /// must state it (`--image-for <board>`), and it must be this board.
    BoardUnverified,
}

/// A stable code for a refusal (`E_`) or a warning (`W_`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Code {
    /// `E_EMPTY`: the image has no bytes.
    Empty,
    /// `E_FORMAT_UNKNOWN`: the content is none of the known formats.
    FormatUnknown,
    /// `E_TOO_BIG`: the image is larger than the flash (or than [`MAX_IMAGE_LEN`]).
    TooBig,
    /// `E_WRONG_CHIP`: the image is for another chip (a UF2 on an ESP32-S3, an ESP image on an
    /// nRF, an ELF for another architecture).
    WrongChip,
    /// `E_WRONG_FORMAT`: the right chip, but a format this chip's path does not take (Intel HEX,
    /// ELF or a raw binary on the nRF52840, which takes a UF2).
    WrongFormat,
    /// `E_DFU_ZIP`: a DFU `.zip` package; use the `.uf2` of the same release.
    DfuZip,
    /// `E_ESP_CHIP_ID`: the ESP image header is not for the ESP32-S3 (chip id 9).
    EspChipId,
    /// `E_ESP_FLASH_SIZE`: the ESP image header asks for more flash than the board has.
    EspFlashSize,
    /// `E_ESP_TABLE`: the partition table of a merged image is invalid, or its app slot holds no
    /// ESP32-S3 app.
    EspTable,
    /// `E_ESP_IMAGE_CORRUPT`: an ESP-IDF image (the app, or the bootloader of a merged image)
    /// whose segments run past its end or past its slot, or whose checksum or appended SHA-256
    /// does not match: a cut-off download or a damaged file.
    EspImageCorrupt,
    /// `E_ESP_APP_HEADER`: an ESP image that is neither merged nor an app (no app descriptor).
    EspAppHeader,
    /// `E_ESP_SECURE_BOOT`: the app of a merged image carries a secure-boot signature block,
    /// which the release layout would cut off; EmberMesh's releases are unsigned.
    EspSecureBoot,
    /// `E_ESP_NODE_TABLE`: the node's partition table is missing, invalid or EmberMesh's own, so
    /// an app alone has no slot to go to; use the `-merged.bin`.
    EspNodeTable,
    /// `E_ESP_APP_SLOT_SIZE`: the app is larger than its slot.
    EspAppSlotSize,
    /// `E_ESP_OTHER_BOARD`: the node runs an EmberMesh image marked for another board (same
    /// partition table, other pin map).
    EspOtherBoard,
    /// `E_UF2_MALFORMED`: bad magic, a payload that is not 256 bytes, misalignment, bad
    /// numbering or conflicting duplicate blocks.
    Uf2Malformed,
    /// `E_UF2_FAMILY`: a block that is not for the nRF52840 family.
    Uf2Family,
    /// `E_UF2_BASE`: the lowest address is not the board's app base.
    Uf2Base,
    /// `E_UF2_RANGE`: data at or above the end of the app area.
    Uf2Range,
    /// `E_HEX_MALFORMED`: an Intel HEX file that does not parse.
    HexMalformed,
    /// `E_ELF_MALFORMED`: an ELF file that is not a well-formed 32-bit little-endian image with
    /// loadable data.
    ElfMalformed,
    /// `E_NRF54_RANGE`: a byte outside the nRF54L15 app area `[0, 0x14A000)`.
    Nrf54Range,
    /// `W_IDENTITY_AT_RISK`: the other firmware may erase or misread the node's data. Always
    /// given.
    IdentityAtRisk,
    /// `W_OVERWRITES_DATA`: the plan writes over one of EmberMesh's data windows.
    OverwritesData,
    /// `W_ESP_FLASH_SMALLER`: the ESP image header gives less flash than the board has.
    EspFlashSmaller,
    /// `W_REPLACES_BOOTLOADER`: a merged image replaces the bootloader and partition table.
    ReplacesBootloader,
    /// `W_DATA_UNDER_PARTITION`: a partition of the new table covers an EmberMesh data window,
    /// so the other firmware may write there later.
    DataUnderPartition,
    /// `W_BOARD_NOT_IN_IMAGE`: the image does not say which board it was built for.
    BoardNotInImage,
}

impl Code {
    /// Every code, refusals first.
    pub const ALL: &'static [Code] = &[
        Code::Empty,
        Code::FormatUnknown,
        Code::TooBig,
        Code::WrongChip,
        Code::WrongFormat,
        Code::DfuZip,
        Code::EspChipId,
        Code::EspFlashSize,
        Code::EspTable,
        Code::EspImageCorrupt,
        Code::EspAppHeader,
        Code::EspSecureBoot,
        Code::EspNodeTable,
        Code::EspAppSlotSize,
        Code::EspOtherBoard,
        Code::Uf2Malformed,
        Code::Uf2Family,
        Code::Uf2Base,
        Code::Uf2Range,
        Code::HexMalformed,
        Code::ElfMalformed,
        Code::Nrf54Range,
        Code::IdentityAtRisk,
        Code::OverwritesData,
        Code::EspFlashSmaller,
        Code::ReplacesBootloader,
        Code::DataUnderPartition,
        Code::BoardNotInImage,
    ];

    /// The stable text of the code, for example `E_UF2_BASE`.
    pub const fn as_str(&self) -> &'static str {
        match self {
            Code::Empty => "E_EMPTY",
            Code::FormatUnknown => "E_FORMAT_UNKNOWN",
            Code::TooBig => "E_TOO_BIG",
            Code::WrongChip => "E_WRONG_CHIP",
            Code::WrongFormat => "E_WRONG_FORMAT",
            Code::DfuZip => "E_DFU_ZIP",
            Code::EspChipId => "E_ESP_CHIP_ID",
            Code::EspFlashSize => "E_ESP_FLASH_SIZE",
            Code::EspTable => "E_ESP_TABLE",
            Code::EspImageCorrupt => "E_ESP_IMAGE_CORRUPT",
            Code::EspAppHeader => "E_ESP_APP_HEADER",
            Code::EspSecureBoot => "E_ESP_SECURE_BOOT",
            Code::EspNodeTable => "E_ESP_NODE_TABLE",
            Code::EspAppSlotSize => "E_ESP_APP_SLOT_SIZE",
            Code::EspOtherBoard => "E_ESP_OTHER_BOARD",
            Code::Uf2Malformed => "E_UF2_MALFORMED",
            Code::Uf2Family => "E_UF2_FAMILY",
            Code::Uf2Base => "E_UF2_BASE",
            Code::Uf2Range => "E_UF2_RANGE",
            Code::HexMalformed => "E_HEX_MALFORMED",
            Code::ElfMalformed => "E_ELF_MALFORMED",
            Code::Nrf54Range => "E_NRF54_RANGE",
            Code::IdentityAtRisk => "W_IDENTITY_AT_RISK",
            Code::OverwritesData => "W_OVERWRITES_DATA",
            Code::EspFlashSmaller => "W_ESP_FLASH_SMALLER",
            Code::ReplacesBootloader => "W_REPLACES_BOOTLOADER",
            Code::DataUnderPartition => "W_DATA_UNDER_PARTITION",
            Code::BoardNotInImage => "W_BOARD_NOT_IN_IMAGE",
        }
    }

    /// Whether the code is a refusal (`E_`) rather than a warning (`W_`).
    pub const fn is_refusal(&self) -> bool {
        matches!(
            self,
            Code::Empty
                | Code::FormatUnknown
                | Code::TooBig
                | Code::WrongChip
                | Code::WrongFormat
                | Code::DfuZip
                | Code::EspChipId
                | Code::EspFlashSize
                | Code::EspTable
                | Code::EspImageCorrupt
                | Code::EspAppHeader
                | Code::EspSecureBoot
                | Code::EspNodeTable
                | Code::EspAppSlotSize
                | Code::EspOtherBoard
                | Code::Uf2Malformed
                | Code::Uf2Family
                | Code::Uf2Base
                | Code::Uf2Range
                | Code::HexMalformed
                | Code::ElfMalformed
                | Code::Nrf54Range
        )
    }
}

impl fmt::Display for Code {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A warning or refusal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Finding {
    /// What was found.
    pub code: Code,
    /// Details: offsets, sizes and fixed hints only, never image content.
    pub detail: String,
}

impl fmt::Display for Finding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code, self.detail)
    }
}

/// The outcome of [`check`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Verdict {
    /// The detected format, if any.
    pub format: Option<Format>,
    /// The write plan: `Some` exactly when there are no refusals and no fact is pending.
    pub plan: Option<Plan>,
    /// Run [`check`] again with [`NodeFacts::esp_table`] filled in (ESP32-S3 app images).
    pub needs_node_table: bool,
    /// Confirmations the user must give before the plan runs.
    pub confirm: Vec<Confirm>,
    /// Warnings to show before any write.
    pub warnings: Vec<Finding>,
    /// Refusals: any one of them means nothing may be written.
    pub refusals: Vec<Finding>,
}

impl Verdict {
    fn new() -> Verdict {
        Verdict {
            format: None,
            plan: None,
            needs_node_table: false,
            confirm: Vec::new(),
            warnings: Vec::new(),
            refusals: Vec::new(),
        }
    }

    pub(crate) fn refuse(&mut self, code: Code, detail: String) {
        debug_assert!(code.is_refusal());
        self.refusals.push(Finding { code, detail });
    }

    pub(crate) fn warn(&mut self, code: Code, detail: String) {
        debug_assert!(!code.is_refusal());
        self.warnings.push(Finding { code, detail });
    }

    /// Whether a warning or refusal with `code` was given.
    pub fn has(&self, code: Code) -> bool {
        self.warnings
            .iter()
            .chain(&self.refusals)
            .any(|f| f.code == code)
    }

    /// Records [`Code::BoardNotInImage`] and asks for [`Confirm::BoardUnverified`].
    pub(crate) fn board_not_in_image(&mut self, detail: String) {
        self.warn(Code::BoardNotInImage, detail);
        if !self.confirm.contains(&Confirm::BoardUnverified) {
            self.confirm.push(Confirm::BoardUnverified);
        }
    }

    /// Whether the plan may run: there is a plan, nothing is refused or pending, and every
    /// confirmation in [`Verdict::confirm`] is among those the user `given`.
    pub fn is_allowed(&self, given: &[Confirm]) -> bool {
        self.plan.is_some()
            && self.refusals.is_empty()
            && !self.needs_node_table
            && self.confirm.iter().all(|c| given.contains(c))
    }
}

/// The content-detected kind of an image, before the per-chip rules.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Zip,
    Uf2,
    Esp,
    Elf,
    Hex,
    Raw,
    Unknown,
}

/// Lowest and highest (inclusive) initial stack pointer of a raw Cortex-M image: the 256 KiB of
/// RAM of both nRF chips. The top of RAM itself is the usual value, so the bound is inclusive.
const RAM_SP: (u32, u32) = (0x2000_0000, 0x2004_0000);

fn detect(board: &BoardSpec, image: &[u8]) -> Kind {
    if image.starts_with(b"PK\x03\x04") {
        Kind::Zip
    } else if uf2::is_uf2(image) {
        Kind::Uf2
    } else if image.first() == Some(&esp::MAGIC) {
        Kind::Esp
    } else if image.starts_with(b"\x7fELF") {
        Kind::Elf
    } else if image.first() == Some(&b':') {
        Kind::Hex
    } else if looks_like_vector_table(board, image) {
        Kind::Raw
    } else {
        Kind::Unknown
    }
}

/// The vector table of a Cortex-M image is at least 16 words; the reset handler follows it.
const VECTORS_LEN: u32 = 0x40;

/// Whether the image starts like a Cortex-M app loaded at the board's app base: the initial stack
/// pointer is in RAM, the reset vector is a Thumb address inside the app area and inside the
/// image itself, past the vector table.
fn looks_like_vector_table(board: &BoardSpec, image: &[u8]) -> bool {
    let (Some(sp), Some(reset)) = (bytes::le32(image, 0), bytes::le32(image, 4)) else {
        return false;
    };
    let entry = reset & !1;
    let in_image = entry
        .checked_sub(board.app.addr)
        .and_then(bytes::idx)
        .is_some_and(|off| off >= VECTORS_LEN as usize && off < image.len());
    (RAM_SP.0..=RAM_SP.1).contains(&sp)
        && reset & 1 == 1
        && in_image
        && board.app.contains(&Region::new(entry, 1))
}

/// Judges `image` for `board`, given what is known of the node.
///
/// The verdict always carries [`Code::IdentityAtRisk`]. It has a plan only when nothing is
/// refused and no node fact is pending; the caller must also obtain every confirmation in
/// [`Verdict::confirm`] before running the plan. Never panics.
pub fn check(board: &BoardSpec, image: &[u8], node: &NodeFacts<'_>) -> Verdict {
    let mut v = Verdict::new();
    let windows: Vec<String> = board.data.iter().map(|r| format!("{r}")).collect();
    v.warn(
        Code::IdentityAtRisk,
        format!(
            "the other firmware may erase, reformat or misread the data at {}",
            windows.join(", ")
        ),
    );
    if image.is_empty() {
        v.refuse(Code::Empty, "the image has 0 bytes".into());
        return v;
    }
    if image.len() > MAX_IMAGE_LEN {
        v.refuse(
            Code::TooBig,
            format!(
                "{} bytes, more than the {MAX_IMAGE_LEN} looked at",
                image.len()
            ),
        );
        return v;
    }
    let plan = match detect(board, image) {
        Kind::Zip => {
            v.refuse(
                Code::DfuZip,
                "a DFU .zip package; use the .uf2 from the same release".into(),
            );
            None
        }
        Kind::Unknown => {
            v.refuse(
                Code::FormatUnknown,
                format!(
                    "{} bytes in no known format (UF2, ESP-IDF image, Intel HEX, ELF, raw \
                     Cortex-M binary)",
                    image.len()
                ),
            );
            None
        }
        Kind::Esp => {
            let format = esp::classify(image);
            v.format = Some(format);
            if board.chip == Chip::Esp32s3 {
                esp::check(board, image, format, node, &mut v)
            } else {
                wrong_chip(&mut v, board, format, Chip::Esp32s3);
                None
            }
        }
        Kind::Uf2 => {
            v.format = Some(Format::Uf2);
            if board.chip == Chip::Nrf52840 {
                uf2::check(board, image, &mut v)
            } else {
                wrong_chip(&mut v, board, Format::Uf2, Chip::Nrf52840);
                None
            }
        }
        Kind::Elf => {
            v.format = Some(Format::Elf);
            nrf54_only(board, image, Format::Elf, &mut v)
        }
        Kind::Hex => {
            v.format = Some(Format::IntelHex);
            nrf54_only(board, image, Format::IntelHex, &mut v)
        }
        Kind::Raw => {
            v.format = Some(Format::RawBin);
            nrf54_only(board, image, Format::RawBin, &mut v)
        }
    };
    if let Some(plan) = &plan {
        warn_data_overwrites(board, plan, &mut v);
    }
    if v.refusals.is_empty() && !v.needs_node_table {
        v.plan = plan;
    }
    v
}

fn wrong_chip(v: &mut Verdict, board: &BoardSpec, format: Format, for_chip: Chip) {
    v.refuse(
        Code::WrongChip,
        format!(
            "this {format} is for the {for_chip}; {} has an {}",
            board.name, board.chip
        ),
    );
}

/// HEX, ELF and raw binaries: the nRF54L15 path only.
fn nrf54_only(board: &BoardSpec, image: &[u8], format: Format, v: &mut Verdict) -> Option<Plan> {
    match board.chip {
        Chip::Nrf54l15 => {}
        Chip::Nrf52840 => {
            v.refuse(
                Code::WrongFormat,
                format!(
                    "the {} takes a .uf2 file, not {format}; use the .uf2 from the same release",
                    board.chip
                ),
            );
            return None;
        }
        Chip::Esp32s3 => {
            v.refuse(
                Code::WrongChip,
                format!(
                    "the {} takes an ESP-IDF -merged.bin or app .bin, not {format}",
                    board.chip
                ),
            );
            return None;
        }
    }
    let spans = match format {
        Format::IntelHex => ihex::spans(image).map_err(|d| (Code::HexMalformed, d)),
        Format::Elf => elf::spans(image),
        _ => u32::try_from(image.len())
            .map(|len| alloc::vec![Region::new(0, len)])
            .map_err(|_| (Code::Nrf54Range, format!("{} bytes", image.len()))),
    };
    let spans = match spans {
        Ok(s) => s,
        Err((code, detail)) => {
            v.refuse(code, detail);
            return None;
        }
    };
    if let Some(out) = spans.iter().find(|s| !board.app.contains(s)) {
        v.refuse(
            Code::Nrf54Range,
            format!("data at {out} is outside the app area {}", board.app),
        );
    }
    v.board_not_in_image(format!(
        "{format} does not say which board it is for; {} and the other nRF54L15 boards \
             differ in radio wiring",
        board.name
    ));
    Some(Plan {
        format,
        steps: alloc::vec![Step::Program {
            format,
            spans: spans.clone(),
        }],
        touches: spans,
    })
}

fn warn_data_overwrites(board: &BoardSpec, plan: &Plan, v: &mut Verdict) {
    for w in board.data {
        if let Some(t) = plan.touches.iter().find(|t| t.overlaps(w)) {
            v.warn(
                Code::OverwritesData,
                format!("the write {t} covers the data window {w}"),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn boards_are_unique_and_consistent() {
        for (i, b) in BOARDS.iter().enumerate() {
            assert_eq!(board(b.name), Some(b));
            assert_eq!(board(b.alias), Some(b));
            for o in &BOARDS[i + 1..] {
                assert!(b.name != o.name && b.alias != o.alias && b.name != o.alias);
            }
            assert!(b.app.end() <= u64::from(b.flash_size), "{}", b.name);
            for d in b.data {
                assert!(!d.overlaps(&b.app) || b.chip == Chip::Esp32s3, "{}", b.name);
                assert!(d.end() <= u64::from(b.flash_size), "{}", b.name);
            }
        }
        assert_eq!(BOARDS.len(), 25);
        for b in BOARDS {
            let want = matches!(
                b.name,
                "xiao-nrf52840"
                    | "lilygo-techo"
                    | "seeed-sensecap-solar"
                    | "seeed-wio-tracker-l1"
                    | "elecrow-thinknode-m1"
            );
            assert_eq!(b.ext, want.then(|| Region::new(0, 0x20_0000)), "{}", b.name);
        }
        assert_eq!(board("nope"), None);
        assert_eq!(board(""), None);
    }

    /// The Heltec WiFi LoRa 32 V4 and V4-R8 share the RAK3112's partition table and tell
    /// themselves apart by the marker. The V3 has its own windows (ZephCore's V3 map), and a
    /// marker too.
    #[test]
    fn the_heltec_boards_carry_a_marker_and_the_v4s_share_a_table() {
        let xiao = board("xiaos3").unwrap();
        let rak = board("rak3112").unwrap();
        for (name, alias, same, prefix) in [
            ("heltec-v4", "hv4", rak, "embermesh-hv4-"),
            ("heltec-v4r8", "hv4r8", rak, "embermesh-hv4r8-"),
            ("lilygo-tbeam-1w", "tbeam1w", rak, "embermesh-tbeam1w-"),
            ("station-g2", "g2", rak, "embermesh-g2-"),
        ] {
            let b = board(name).unwrap();
            assert_eq!(board(alias), Some(b));
            assert_eq!(b.chip, Chip::Esp32s3);
            assert_eq!(
                (b.flash_size, b.app, b.data),
                (same.flash_size, same.app, same.data),
                "{name}"
            );
            assert_eq!(b.marker_prefix, Some(prefix));
        }
        let v3 = board("hv3").unwrap();
        assert_eq!(v3.name, "heltec-v3");
        assert_eq!(v3.marker_prefix, Some("embermesh-hv3-"));
        assert_eq!((v3.flash_size, v3.app), (xiao.flash_size, xiao.app));
        assert_eq!(
            v3.data,
            &[
                Region::new(0x79_C000, 0x4000),
                Region::new(0x7A_0000, 0x6_0000)
            ]
        );
        assert!(
            v3.data
                .iter()
                .all(|w| xiao.data.iter().all(|x| !w.overlaps(x)))
        );
        // /lfs ends at the end of the V3's flash, as in ZephCore's V3 map.
        assert_eq!(v3.data[1].end(), u64::from(v3.flash_size));
    }

    /// The T-Beam Supreme has the Heltec V3's flash and windows: only its name and marker tell
    /// the two apart.
    #[test]
    fn the_supreme_has_the_v3_layout_under_its_own_marker() {
        let s = board("lilygo-tbeam-supreme").unwrap();
        let v3 = board("hv3").unwrap();
        assert_eq!(board("tbeams3"), Some(s));
        assert_eq!(
            (s.chip, s.flash_size, s.app, s.data, s.ext),
            (v3.chip, v3.flash_size, v3.app, v3.data, v3.ext)
        );
        assert_eq!(s.marker_prefix, Some("embermesh-tbeams3-"));
        assert_ne!(s.marker_prefix, v3.marker_prefix);
    }

    /// No alias is used twice (as a name or an alias), and no marker starts another board's.
    #[test]
    fn aliases_and_markers_do_not_clash() {
        for a in BOARDS {
            for b in BOARDS.iter().filter(|b| b.name != a.name) {
                assert!(a.alias != b.alias && a.alias != b.name, "{}", a.alias);
                if let (Some(x), Some(y)) = (a.marker_prefix, b.marker_prefix) {
                    assert!(!y.starts_with(x), "{x} vs {y}");
                }
            }
        }
    }

    #[test]
    fn the_rak4631_is_the_rak3401_with_no_short_alias() {
        let r4631 = board("rak4631").unwrap();
        let r3401 = board("rak3401-1w").unwrap();
        assert_eq!(board("rak"), Some(r3401));
        assert_eq!(r4631.alias, "rak4631");
        assert_ne!(r4631, r3401);
        assert_eq!(
            (
                r4631.chip,
                r4631.flash_size,
                r4631.app,
                r4631.data,
                r4631.ext
            ),
            (
                r3401.chip,
                r3401.flash_size,
                r3401.app,
                r3401.data,
                r3401.ext
            )
        );
        assert_eq!(r4631.app.addr, 0x2_6000);
    }

    #[test]
    fn the_t096_has_the_t1_layout_under_its_own_names() {
        let t096 = board("heltec-t096").unwrap();
        let t1 = board("heltec-t1").unwrap();
        assert_eq!(board("t096"), Some(t096));
        assert_eq!(board("t1"), Some(t1));
        assert_ne!(t096, t1);
        assert_eq!(
            (t096.chip, t096.flash_size, t096.app, t096.data, t096.ext),
            (t1.chip, t1.flash_size, t1.app, t1.data, t1.ext)
        );
        assert_eq!(t096.app.addr, 0x2_6000);
        assert_eq!(board("t96"), None);
    }

    #[test]
    fn the_t1000e_has_the_xiao_app_base_and_no_external_flash() {
        let t = board("seeed-t1000e").unwrap();
        let x = board("xiao-nrf52840").unwrap();
        assert_eq!(board("t1000e"), Some(t));
        assert_ne!(t, x);
        assert_eq!(t.alias, "t1000e");
        assert_eq!((t.chip, t.flash_size, t.app), (x.chip, x.flash_size, x.app));
        assert_eq!(t.app.addr, 0x2_7000);
        assert_eq!(t.data, x.data);
        assert_eq!(t.ext, None);
        assert_eq!(board("t1000"), None);
        assert_eq!(board("seeed"), None);
    }

    #[test]
    fn the_solar_node_has_the_xiao_layout_with_its_external_flash() {
        let s = board("seeed-sensecap-solar").unwrap();
        let x = board("xiao-nrf52840").unwrap();
        assert_eq!(board("solar-p1"), Some(s));
        assert_ne!(s, x);
        assert_eq!(
            (s.chip, s.flash_size, s.app, s.data, s.ext),
            (x.chip, x.flash_size, x.app, x.data, x.ext)
        );
        assert_eq!(s.app.addr, 0x2_7000);
        assert_eq!(s.ext, Some(EXT_QSPI));
        assert_eq!(board("solar"), None);
    }

    #[test]
    fn the_t114_has_the_t1_layout_under_its_own_names() {
        let t114 = board("heltec-t114").unwrap();
        let t1 = board("heltec-t1").unwrap();
        assert_eq!(board("t114"), Some(t114));
        assert_ne!(t114, t1);
        assert_eq!(
            (t114.chip, t114.flash_size, t114.app, t114.data, t114.ext),
            (t1.chip, t1.flash_size, t1.app, t1.data, t1.ext)
        );
        assert_eq!(t114.app.addr, 0x2_6000);
        assert_eq!(board("t14"), None);
    }

    #[test]
    fn the_wio_l1_and_the_wismesh_tag_have_their_siblings_layouts() {
        for (name, alias, like, base) in [
            ("seeed-wio-tracker-l1", "wio-l1", "xiao-nrf52840", 0x2_7000),
            ("rak-wismesh-tag", "wismesh-tag", "rak4631", 0x2_6000),
        ] {
            let b = board(name).unwrap();
            let s = board(like).unwrap();
            assert_eq!(board(alias), Some(b));
            assert_ne!(b, s);
            assert_eq!(
                (b.chip, b.flash_size, b.app, b.data, b.ext),
                (s.chip, s.flash_size, s.app, s.data, s.ext),
                "{name}"
            );
            assert_eq!(b.app.addr, base, "{name}");
        }
        assert_eq!(board("wio"), None);
        assert_eq!(board("tag"), None);
    }

    #[test]
    fn the_thinknode_m3_has_the_rak4631_layout() {
        let m3 = board("elecrow-thinknode-m3").unwrap();
        let rak = board("rak4631").unwrap();
        assert_eq!(board("m3"), Some(m3));
        assert_eq!(
            (m3.chip, m3.flash_size, m3.app, m3.data, m3.ext),
            (rak.chip, rak.flash_size, rak.app, rak.data, rak.ext)
        );
        assert_eq!(m3.app.addr, 0x2_6000);
        for near in ["thinknode", "thinknode-m3", "m6", "M3"] {
            assert_eq!(board(near), None, "{near}");
        }
    }

    #[test]
    fn the_thinknode_m1_has_the_techo_layout_and_the_techo_lite_the_t1s() {
        for (name, alias, like) in [
            ("elecrow-thinknode-m1", "m1", "lilygo-techo"),
            ("lilygo-techo-lite", "techo-lite", "heltec-t1"),
        ] {
            let b = board(name).unwrap();
            let s = board(like).unwrap();
            assert_eq!(board(alias), Some(b));
            assert_eq!(
                (b.chip, b.flash_size, b.app, b.data, b.ext),
                (s.chip, s.flash_size, s.app, s.data, s.ext),
                "{name}"
            );
            assert_eq!(b.app.addr, 0x2_6000);
        }
        for near in ["thinknode-m1", "M1", "lite", "t-echo-lite"] {
            assert_eq!(board(near), None, "{near}");
        }
    }

    #[test]
    fn region_arithmetic_does_not_overflow() {
        let top = Region::new(u32::MAX, u32::MAX);
        assert_eq!(top.end(), 2 * u64::from(u32::MAX));
        assert!(top.overlaps(&Region::new(u32::MAX, 1)));
        assert!(!Region::new(0, 0).overlaps(&Region::new(0, 10)));
        assert!(!Region::new(0, 4).overlaps(&Region::new(4, 4)));
        assert!(Region::new(0, 8).contains(&Region::new(4, 4)));
        assert!(!Region::new(0, 8).contains(&Region::new(4, 5)));
    }

    #[test]
    fn codes_are_unique_and_prefixed() {
        for (i, c) in Code::ALL.iter().enumerate() {
            let s = c.as_str();
            assert_eq!(s.starts_with("E_"), c.is_refusal(), "{s}");
            assert!(s.starts_with("E_") || s.starts_with("W_"), "{s}");
            assert!(Code::ALL[i + 1..].iter().all(|o| o.as_str() != s));
        }
    }

    #[test]
    fn the_stack_pointer_may_be_the_top_of_ram() {
        let b = board("xiao54").expect("a known board");
        let img = |sp: u32, reset: u32, len: usize| {
            let mut v = alloc::vec![0u8; len];
            v[..4].copy_from_slice(&sp.to_le_bytes());
            v[4..8].copy_from_slice(&reset.to_le_bytes());
            v
        };
        assert!(looks_like_vector_table(
            b,
            &img(0x2004_0000, 0x1235, 0x2000)
        ));
        assert!(!looks_like_vector_table(
            b,
            &img(0x2004_0004, 0x1235, 0x2000)
        ));
        assert!(
            !looks_like_vector_table(b, &img(0x2000_8000, 0x1234, 0x2000)),
            "even reset"
        );
        assert!(!looks_like_vector_table(
            b,
            &img(0x2000_8000, 0x14_A001, 0x20_0000)
        ));
        assert!(!looks_like_vector_table(
            b,
            &img(0x2004_0000, 0x1235, 8)[..7]
        ));
    }

    #[test]
    fn the_reset_vector_must_point_into_the_image_past_the_vectors() {
        let b = board("xiao54").expect("a known board");
        let img = |reset: u32, len: usize| {
            let mut v = alloc::vec![0u8; len];
            v[..4].copy_from_slice(&0x2004_0000u32.to_le_bytes());
            v[4..8].copy_from_slice(&reset.to_le_bytes());
            v
        };
        assert!(looks_like_vector_table(b, &img(0x41, 0x100)));
        assert!(looks_like_vector_table(b, &img(0xFF, 0x100)));
        assert!(
            !looks_like_vector_table(b, &img(0x3F, 0x100)),
            "inside the vectors"
        );
        assert!(
            !looks_like_vector_table(b, &img(0x101, 0x100)),
            "past the image"
        );
        assert!(
            !looks_like_vector_table(b, &img(0x1235, 8)),
            "eight bytes only"
        );
        // nRF52: the image is loaded at the board's base.
        let x = board("xiao").expect("a known board");
        assert!(looks_like_vector_table(x, &img(0x2_7101, 0x1000)));
        assert!(
            !looks_like_vector_table(x, &img(0x101, 0x1000)),
            "below the base"
        );
    }
}
