//! The board and role table: the one place that says which images exist, how each is built and
//! where it links.

use std::fmt;

/// A chip the firmware builds for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Chip {
    /// nRF52840 behind the Adafruit UF2 bootloader.
    Nrf52840,
    /// nRF54L15, flashed over SWD.
    Nrf54l15,
}

impl Chip {
    /// The Cargo feature that selects the chip in `fw-nrf`.
    pub const fn feature(self) -> &'static str {
        match self {
            Chip::Nrf52840 => "nrf52840",
            Chip::Nrf54l15 => "nrf54l15",
        }
    }

    /// Explicit `--target` for cargo. The nRF52840 target is the default of `fw-nrf/.cargo`.
    pub const fn cargo_target(self) -> Option<&'static str> {
        match self {
            Chip::Nrf52840 => None,
            Chip::Nrf54l15 => Some("thumbv8m.main-none-eabihf"),
        }
    }

    /// Directory below `fw-nrf/target` that holds the release ELFs.
    pub const fn target_dir(self) -> &'static str {
        match self {
            Chip::Nrf52840 => "thumbv7em-none-eabihf",
            Chip::Nrf54l15 => "thumbv8m.main-none-eabihf",
        }
    }

    /// End of the application window (exclusive).
    pub const fn limit(self) -> u32 {
        match self {
            Chip::Nrf52840 => 0xD_0000,
            Chip::Nrf54l15 => 0x14_A000,
        }
    }

    /// Start of RAM as the linker sees it.
    pub const fn ram_start(self) -> u32 {
        match self {
            Chip::Nrf52840 => 0x2000_0008,
            Chip::Nrf54l15 => 0x2000_0000,
        }
    }

    /// Image size in bytes above which the build fails.
    pub const fn fail_bytes(self) -> u32 {
        match self {
            Chip::Nrf52840 => 640 * 1024,
            Chip::Nrf54l15 => self.limit(),
        }
    }
}

/// A supported board.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Board {
    /// Seeed XIAO nRF52840.
    Xiao,
    /// Heltec Mesh Node T1.
    HeltecT1,
    /// RAK3401 with the RAK13302 1 W front end.
    Rak3401,
    /// LilyGo T-Echo.
    Techo,
    /// Seeed XIAO nRF54L15.
    Xiao54,
}

impl Board {
    /// Every board, in table order.
    pub const ALL: [Board; 5] = [
        Board::Xiao,
        Board::HeltecT1,
        Board::Rak3401,
        Board::Techo,
        Board::Xiao54,
    ];

    /// Canonical command-line name.
    pub const fn name(self) -> &'static str {
        match self {
            Board::Xiao => "xiao-nrf52840",
            Board::HeltecT1 => "heltec-t1",
            Board::Rak3401 => "rak3401-1w",
            Board::Techo => "lilygo-techo",
            Board::Xiao54 => "xiao-nrf54l15",
        }
    }

    const fn alias(self) -> &'static str {
        match self {
            Board::Xiao => "xiao",
            Board::HeltecT1 => "t1",
            Board::Rak3401 => "rak",
            Board::Techo => "techo",
            Board::Xiao54 => "xiao54",
        }
    }

    /// Looks a board up by its canonical name or short alias.
    pub fn parse(s: &str) -> Option<Board> {
        Board::ALL
            .into_iter()
            .find(|b| s == b.name() || s == b.alias())
    }
}

impl fmt::Display for Board {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// What an image does. The first five are shipped roles; `Maint` is a tool image; the last two
/// are bring-up tests.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Role {
    /// Companion radio.
    Companion,
    /// Repeater.
    Repeater,
    /// Room server.
    RoomServer,
    /// Sensor node.
    Sensor,
    /// KISS modem.
    Kiss,
    /// The backup and restore server: a tool image flashed in place of a node, never a node.
    Maint,
    /// Hardware bring-up image.
    Bringup,
    /// On-target P-256 known-answer test.
    P256Selftest,
}

impl Role {
    const ALL: [Role; 8] = [
        Role::Companion,
        Role::Repeater,
        Role::RoomServer,
        Role::Sensor,
        Role::Kiss,
        Role::Maint,
        Role::Bringup,
        Role::P256Selftest,
    ];

    /// Canonical command-line name.
    pub const fn name(self) -> &'static str {
        match self {
            Role::Companion => "companion",
            Role::Repeater => "repeater",
            Role::RoomServer => "room-server",
            Role::Sensor => "sensor",
            Role::Kiss => "kiss",
            Role::Maint => "maint",
            Role::Bringup => "bringup",
            Role::P256Selftest => "p256-selftest",
        }
    }

    /// Looks a role up by name; `_` and `-` are interchangeable.
    pub fn parse(s: &str) -> Option<Role> {
        let s = s.replace('_', "-");
        Role::ALL.into_iter().find(|r| r.name() == s)
    }

    /// Bring-up and self-test roles are never shipped and keep their own log set.
    pub const fn is_dev(self) -> bool {
        matches!(self, Role::Bringup | Role::P256Selftest)
    }

    /// Tool images are built with the nRF52840 set but are not node firmware: they are never
    /// counted as shipped nodes, and the flash tooling names them as tools.
    pub const fn is_tool(self) -> bool {
        matches!(self, Role::Maint)
    }

    /// Free RAM (KiB) wanted between the statics and the stack; 0 for none.
    pub const fn min_free_kib(self) -> u32 {
        match self {
            Role::Companion => 16,
            Role::Bringup | Role::P256Selftest => 0,
            _ => 64,
        }
    }
}

impl fmt::Display for Role {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// A per-board `fw-nrf` Cargo feature. This table is the only place that chooses them; `xtask` adds
/// the chip and log features (see `image::features`) and nothing else. `off-after-unplug` is a
/// bench feature that no row uses; add a variant here if a row ever needs it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Feature {
    /// Driver for the external QSPI flash (`/ext`).
    Qspi,
    /// Screen and UI.
    Display,
    /// SSD1681 e-paper in place of the TFT; implies `display` in `fw-nrf`.
    Epd,
    /// GPS receiver.
    Gps,
    /// On-target P-256 known-answer test.
    P256Selftest,
}

impl Feature {
    /// The `fw-nrf` Cargo feature name.
    pub const fn name(self) -> &'static str {
        match self {
            Feature::Qspi => "qspi",
            Feature::Display => "display",
            Feature::Epd => "epd",
            Feature::Gps => "gps",
            Feature::P256Selftest => "p256-selftest",
        }
    }
}

impl fmt::Display for Feature {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// One buildable image.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Image {
    /// Board it runs on.
    pub board: Board,
    /// Role it plays.
    pub role: Role,
    /// Cargo binary name; also the output file stem.
    pub bin: &'static str,
    /// Chip it is built for.
    pub chip: Chip,
    /// Cargo features on top of the chip and log features.
    pub features: &'static [Feature],
    /// Flash address the image links at.
    pub base: u32,
    /// Flash size (KiB) above which the build warns; 0 for no target.
    pub target_kib: u32,
    /// Whether the image is a shipped node image; debug-only and tool images are not.
    pub shipped: bool,
}

const fn img(
    board: Board,
    role: Role,
    bin: &'static str,
    features: &'static [Feature],
    base: u32,
    target_kib: u32,
) -> Image {
    let chip = match board {
        Board::Xiao54 => Chip::Nrf54l15,
        _ => Chip::Nrf52840,
    };
    Image {
        board,
        role,
        bin,
        chip,
        features,
        base,
        target_kib,
        shipped: !role.is_dev() && !role.is_tool(),
    }
}

const XIAO_BASE: u32 = 0x27000;
const S140V6_BASE: u32 = 0x26000;

use Board::{HeltecT1, Rak3401, Techo, Xiao, Xiao54};
use Role::{Bringup, Companion, Kiss, Maint, P256Selftest, Repeater, RoomServer, Sensor};

const DISPLAY_EPD_GPS: &[Feature] = &[Feature::Qspi, Feature::Display, Feature::Epd, Feature::Gps];

/// Every image, in build order. Each image is its own cargo invocation.
pub const IMAGES: [Image; 30] = [
    img(
        Xiao,
        Repeater,
        "xiao_nrf52840_repeater",
        &[Feature::Qspi],
        XIAO_BASE,
        450,
    ),
    img(
        Xiao,
        Companion,
        "xiao_nrf52840_companion",
        &[Feature::Qspi],
        XIAO_BASE,
        560,
    ),
    img(
        HeltecT1,
        Repeater,
        "heltec_t1_repeater",
        &[Feature::Gps],
        S140V6_BASE,
        450,
    ),
    img(
        HeltecT1,
        Companion,
        "heltec_t1_companion",
        &[Feature::Display, Feature::Gps],
        S140V6_BASE,
        600,
    ),
    img(
        Rak3401,
        Repeater,
        "rak3401_1w_repeater",
        &[],
        S140V6_BASE,
        450,
    ),
    img(
        Rak3401,
        Companion,
        "rak3401_1w_companion",
        &[],
        S140V6_BASE,
        560,
    ),
    img(
        Xiao,
        RoomServer,
        "xiao_nrf52840_room_server",
        &[Feature::Qspi],
        XIAO_BASE,
        360,
    ),
    img(
        Xiao,
        Sensor,
        "xiao_nrf52840_sensor",
        &[Feature::Qspi],
        XIAO_BASE,
        360,
    ),
    img(
        Xiao,
        Kiss,
        "xiao_nrf52840_kiss",
        &[Feature::Qspi],
        XIAO_BASE,
        240,
    ),
    img(
        HeltecT1,
        RoomServer,
        "heltec_t1_room_server",
        &[Feature::Gps],
        S140V6_BASE,
        360,
    ),
    img(
        HeltecT1,
        Sensor,
        "heltec_t1_sensor",
        &[Feature::Gps],
        S140V6_BASE,
        360,
    ),
    img(HeltecT1, Kiss, "heltec_t1_kiss", &[], S140V6_BASE, 240),
    img(
        Techo,
        Repeater,
        "lilygo_techo_repeater",
        DISPLAY_EPD_GPS,
        S140V6_BASE,
        450,
    ),
    img(
        Techo,
        Companion,
        "lilygo_techo_companion",
        DISPLAY_EPD_GPS,
        S140V6_BASE,
        600,
    ),
    img(
        Techo,
        RoomServer,
        "lilygo_techo_room_server",
        &[Feature::Qspi, Feature::Gps],
        S140V6_BASE,
        360,
    ),
    img(
        Techo,
        Sensor,
        "lilygo_techo_sensor",
        &[Feature::Qspi, Feature::Gps],
        S140V6_BASE,
        360,
    ),
    img(
        Techo,
        Kiss,
        "lilygo_techo_kiss",
        &[Feature::Qspi],
        S140V6_BASE,
        240,
    ),
    // Tool images: the backup and restore server, one per nRF52840 board. Warn-only size gate.
    img(
        Xiao,
        Maint,
        "xiao_nrf52840_maint",
        &[Feature::Qspi],
        XIAO_BASE,
        48,
    ),
    img(HeltecT1, Maint, "heltec_t1_maint", &[], S140V6_BASE, 48),
    img(Rak3401, Maint, "rak3401_1w_maint", &[], S140V6_BASE, 48),
    img(
        Techo,
        Maint,
        "lilygo_techo_maint",
        &[Feature::Qspi],
        S140V6_BASE,
        48,
    ),
    img(Xiao, Bringup, "bringup", &[Feature::Qspi], XIAO_BASE, 0),
    img(
        HeltecT1,
        P256Selftest,
        "p256_selftest",
        &[Feature::P256Selftest],
        S140V6_BASE,
        0,
    ),
    img(Xiao54, Companion, "xiao_nrf54l15_companion", &[], 0, 560),
    img(Xiao54, Repeater, "xiao_nrf54l15_repeater", &[], 0, 450),
    img(Xiao54, RoomServer, "xiao_nrf54l15_room_server", &[], 0, 360),
    img(Xiao54, Sensor, "xiao_nrf54l15_sensor", &[], 0, 360),
    img(Xiao54, Kiss, "xiao_nrf54l15_kiss", &[], 0, 240),
    img(Xiao54, Bringup, "bringup_nrf54", &[], 0, 0),
    img(
        Xiao54,
        P256Selftest,
        "p256_selftest",
        &[Feature::P256Selftest],
        0,
        0,
    ),
];

/// Finds the image for a board and role.
pub fn find(board: Board, role: Role) -> Option<&'static Image> {
    IMAGES.iter().find(|i| i.board == board && i.role == role)
}

impl Image {
    /// True for nRF54 debug-only images: they exist only as the `-dev` variant.
    pub fn dev_only(&self) -> bool {
        self.chip == Chip::Nrf54l15 && !self.shipped
    }

    /// Output file stem for the release or the `-dev` variant.
    pub fn stem(&self, dev: bool) -> String {
        if dev || self.dev_only() {
            format!("{}-dev", self.bin)
        } else {
            self.bin.to_string()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn counts_match_the_shipped_set() {
        let count = |chip| {
            IMAGES
                .iter()
                .filter(|i| i.chip == chip && i.shipped)
                .count()
        };
        assert_eq!((count(Chip::Nrf52840), count(Chip::Nrf54l15)), (17, 5));
    }

    #[test]
    fn rows_are_unique_per_board_and_role() {
        let mut seen = HashSet::new();
        for i in &IMAGES {
            assert!(seen.insert((i.board, i.role)), "{} {}", i.board, i.role);
        }
    }

    #[test]
    fn bin_names_are_unique_per_chip() {
        let mut seen = HashSet::new();
        for i in &IMAGES {
            assert!(seen.insert((i.chip, i.bin)), "{}", i.bin);
        }
    }

    #[test]
    fn bases_follow_the_softdevice_layout() {
        for i in &IMAGES {
            let want = match i.board {
                Board::Xiao => 0x27000,
                Board::Xiao54 => 0,
                _ => 0x26000,
            };
            assert_eq!(i.base, want, "{}", i.bin);
            assert!(i.base < i.chip.limit());
        }
    }

    #[test]
    fn shipped_bin_names_are_board_prefix_plus_role() {
        for i in IMAGES.iter().filter(|i| i.shipped) {
            let prefix = match i.board {
                Board::Xiao => "xiao_nrf52840",
                Board::HeltecT1 => "heltec_t1",
                Board::Rak3401 => "rak3401_1w",
                Board::Techo => "lilygo_techo",
                Board::Xiao54 => "xiao_nrf54l15",
            };
            let want = format!("{prefix}_{}", i.role.name().replace('-', "_"));
            assert_eq!(i.bin, want);
        }
    }

    #[test]
    fn qspi_only_on_xiao_and_techo_nrf52() {
        for i in &IMAGES {
            let has = i.features.contains(&Feature::Qspi);
            let want = i.chip == Chip::Nrf52840 && matches!(i.board, Board::Xiao | Board::Techo);
            assert_eq!(has, want, "{}", i.bin);
        }
    }

    #[test]
    fn features_suit_the_chip_and_the_shipped_set() {
        for i in &IMAGES {
            let mut seen = HashSet::new();
            for f in i.features {
                assert!(seen.insert(f), "{} repeats {f}", i.bin);
                if i.chip == Chip::Nrf54l15 {
                    assert_eq!(*f, Feature::P256Selftest, "{} has {f}", i.bin);
                }
                if i.shipped {
                    assert_ne!(*f, Feature::P256Selftest, "{}", i.bin);
                }
            }
            assert_eq!(
                i.features.contains(&Feature::P256Selftest),
                i.role == Role::P256Selftest,
                "{}",
                i.bin
            );
        }
    }

    #[test]
    fn epd_rows_also_list_display() {
        let has = |b, r, f| find(b, r).unwrap().features.contains(&f);
        assert!(has(Board::HeltecT1, Role::Companion, Feature::Display));
        assert!(has(Board::Techo, Role::Companion, Feature::Epd));
        for i in IMAGES.iter().filter(|i| i.features.contains(&Feature::Epd)) {
            assert!(i.features.contains(&Feature::Display), "{}", i.bin);
        }
    }

    #[test]
    fn debug_only_and_tool_rows_are_not_shipped() {
        for i in &IMAGES {
            assert_eq!(
                i.shipped,
                !i.role.is_dev() && !i.role.is_tool(),
                "{}",
                i.bin
            );
        }
    }

    #[test]
    fn every_nrf52_board_has_a_maint_tool_image() {
        for b in [Board::Xiao, Board::HeltecT1, Board::Rak3401, Board::Techo] {
            let i = find(b, Role::Maint).unwrap_or_else(|| panic!("{b} has no maint image"));
            assert!(!i.shipped && i.chip == Chip::Nrf52840, "{}", i.bin);
            assert!(i.bin.ends_with("_maint"), "{}", i.bin);
        }
        assert!(find(Board::Xiao54, Role::Maint).is_none());
        assert_eq!(Role::parse("maint"), Some(Role::Maint));
    }

    #[test]
    fn size_targets_follow_the_role() {
        for i in &IMAGES {
            let display = matches!(i.board, Board::HeltecT1 | Board::Techo);
            let want = match i.role {
                Role::Companion if display => 600,
                Role::Companion => 560,
                Role::Repeater => 450,
                Role::RoomServer | Role::Sensor => 360,
                Role::Kiss => 240,
                Role::Maint => 48,
                Role::Bringup | Role::P256Selftest => 0,
            };
            assert_eq!(i.target_kib, want, "{}", i.bin);
        }
    }

    /// The limits and targets the retired `build-uf2.sh` used: `report()` (role targets and free-RAM
    /// minimums), its `image_target_kib` overrides, `limit`, `fail_bytes` and `ram_start`.
    #[test]
    fn gates_match_the_retired_script() {
        const KB: u32 = 1024;
        assert_eq!(Chip::Nrf52840.limit(), 0xD0000);
        assert_eq!(Chip::Nrf52840.ram_start(), 0x2000_0008);
        assert_eq!(Chip::Nrf52840.fail_bytes(), 640 * KB);
        assert_eq!(Chip::Nrf54l15.limit(), 0x14A000);
        assert_eq!(Chip::Nrf54l15.ram_start(), 0x2000_0000);
        assert_eq!(Chip::Nrf54l15.fail_bytes(), 0x14A000);
        for i in &IMAGES {
            let (target, min_free) = match i.role {
                Role::Companion => (560, 16),
                Role::Repeater => (450, 64),
                Role::RoomServer | Role::Sensor => (360, 64),
                Role::Kiss => (240, 64),
                Role::Maint => (48, 64),
                Role::Bringup | Role::P256Selftest => (0, 0),
            };
            let target = match i.bin {
                "heltec_t1_companion" | "lilygo_techo_companion" => 600,
                _ => target,
            };
            assert_eq!(i.target_kib, target, "{} target", i.bin);
            assert_eq!(i.role.min_free_kib(), min_free, "{} free RAM", i.bin);
        }
    }

    #[test]
    fn board_names_and_aliases_parse() {
        for (s, b) in [
            ("xiao-nrf52840", Board::Xiao),
            ("xiao", Board::Xiao),
            ("heltec-t1", Board::HeltecT1),
            ("t1", Board::HeltecT1),
            ("rak3401-1w", Board::Rak3401),
            ("rak", Board::Rak3401),
            ("lilygo-techo", Board::Techo),
            ("techo", Board::Techo),
            ("xiao-nrf54l15", Board::Xiao54),
            ("xiao54", Board::Xiao54),
        ] {
            assert_eq!(Board::parse(s), Some(b), "{s}");
        }
        assert_eq!(Board::parse("XIAO"), None);
        assert_eq!(Board::parse(""), None);
    }

    #[test]
    fn role_names_parse_with_either_separator() {
        assert_eq!(Role::parse("room_server"), Some(Role::RoomServer));
        assert_eq!(Role::parse("room-server"), Some(Role::RoomServer));
        assert_eq!(Role::parse("p256_selftest"), Some(Role::P256Selftest));
        assert_eq!(Role::parse("nope"), None);
    }

    #[test]
    fn nrf54_debug_images_are_dev_variants() {
        let bring = find(Board::Xiao54, Role::Bringup).unwrap();
        assert_eq!(bring.stem(false), "bringup_nrf54-dev");
        let comp = find(Board::Xiao54, Role::Companion).unwrap();
        assert_eq!(comp.stem(false), "xiao_nrf54l15_companion");
        assert_eq!(comp.stem(true), "xiao_nrf54l15_companion-dev");
        let rak = find(Board::Rak3401, Role::Companion).unwrap();
        assert_eq!(rak.stem(false), "rak3401_1w_companion");
    }
}
