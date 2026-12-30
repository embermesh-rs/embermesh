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
    /// ESP32-S3, built in `fw-esp` and flashed over its USB-Serial-JTAG port with `espflash`.
    Esp32s3,
}

impl Chip {
    /// The Cargo feature that selects the chip in `fw-nrf` (and `fw-esp`).
    pub const fn feature(self) -> &'static str {
        match self {
            Chip::Nrf52840 => "nrf52840",
            Chip::Nrf54l15 => "nrf54l15",
            Chip::Esp32s3 => "esp32s3",
        }
    }

    /// Explicit `--target` for cargo. The nRF52840 target is the default of `fw-nrf/.cargo`.
    pub const fn cargo_target(self) -> Option<&'static str> {
        match self {
            Chip::Nrf52840 => None,
            Chip::Nrf54l15 => Some("thumbv8m.main-none-eabihf"),
            // The target is the default of `fw-esp/.cargo`.
            Chip::Esp32s3 => None,
        }
    }

    /// Directory below the firmware's `target` that holds the release ELFs.
    pub const fn target_dir(self) -> &'static str {
        match self {
            Chip::Nrf52840 => "thumbv7em-none-eabihf",
            Chip::Nrf54l15 => "thumbv8m.main-none-eabihf",
            Chip::Esp32s3 => "xtensa-esp32s3-none-elf",
        }
    }

    /// End of the application window (exclusive). On the ESP32-S3 an image must fit the smallest
    /// OTA slot of either board (the XIAO's `ota_1`, 0x1BC000), so it is measured from the base
    /// as 0x10000 + 0x1BC000, and a RAK3112 image is held to it too.
    pub const fn limit(self) -> u32 {
        match self {
            Chip::Nrf52840 => 0xD_0000,
            Chip::Nrf54l15 => 0x14_A000,
            Chip::Esp32s3 => 0x1_0000 + 0x1B_C000,
        }
    }

    /// Start of RAM as the linker sees it. Unused on the ESP32-S3, which has no RAM gate.
    pub const fn ram_start(self) -> u32 {
        match self {
            Chip::Nrf52840 => 0x2000_0008,
            Chip::Nrf54l15 => 0x2000_0000,
            Chip::Esp32s3 => 0,
        }
    }

    /// Image size in bytes above which the build fails. On the ESP32-S3 it is the size of the
    /// `.bin` (flash from the application base) against the smallest OTA slot (the XIAO's
    /// `ota_1`), so every image can be installed into either slot. A board with larger slots can
    /// set its own limit ([`Board::fail_bytes`]); [`Image::fail_bytes`] picks the one that applies.
    pub const fn fail_bytes(self) -> u32 {
        match self {
            Chip::Nrf52840 => 640 * 1024,
            Chip::Nrf54l15 => self.limit(),
            Chip::Esp32s3 => 0x1B_C000,
        }
    }
}

/// How far a board has come towards a supported release.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BoardStatus {
    /// Tested on hardware, and soaked or in daily use: released without a caveat. (The T-Deck is in
    /// daily use; no 24 h soak is on record.)
    Released,
    /// Built and released, but marked "Untested" in the release notes and the web flasher: not
    /// tested on hardware, or not soaked yet. Expect bugs.
    Untested,
    /// Built for development and test only; never released.
    Unreleased,
}

impl BoardStatus {
    /// The status name used in `list --json` and by the web flasher.
    pub const fn name(self) -> &'static str {
        match self {
            BoardStatus::Released => "released",
            BoardStatus::Untested => "untested",
            BoardStatus::Unreleased => "unreleased",
        }
    }

    /// Whether the board's node images go into the release assets.
    pub const fn releasable(self) -> bool {
        matches!(self, BoardStatus::Released | BoardStatus::Untested)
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
    /// AB Labs XIAO LR2021 carrier with a Seeed XIAO nRF54L15 (LR2021 radio, not SX1262).
    Xiao54Lr2021,
    /// Seeed XIAO ESP32-S3 with the Wio-SX1262 (8 MB flash).
    XiaoEsp32s3,
    /// RAK3112 (ESP32-S3R8, 16 MB flash). Released, marked untested.
    Rak3112,
    /// RAK4631 WisBlock core (nRF52840, SX1262; the RAK4631 module on a WisBlock base). Released
    /// (tested on hardware as a repeater). Its stock bootloader reports the same
    /// board identity as the RAK3401's, so a bootloader cannot tell the two apart.
    Rak4631,
    /// LilyGo T-Deck (ESP32-S3, SX1262, ST7789 display, keyboard and trackball; 16 MB flash).
    /// Released (the companion only, with the display).
    LilygoTdeck,
    /// Heltec Mesh Node T096 (nRF52840, SX1262 behind a KCT8103L PA/LNA). Released, as the T1.
    HeltecT096,
    /// Heltec WiFi LoRa 32 V3 (ESP32-S3FN8: 8 MB flash, no PSRAM; the USB port is a CP2102 UART
    /// bridge, not the chip's own USB). Released, marked untested.
    HeltecV3,
    /// Heltec WiFi LoRa 32 V4 (ESP32-S3R2: 16 MB flash, 2 MB quad PSRAM; native USB-Serial-JTAG).
    /// Released, marked untested.
    HeltecV4,
    /// Heltec WiFi LoRa 32 V4-R8 (ESP32-S3R8: 16 MB flash, 8 MB octal PSRAM; another pinout than
    /// the V4). Released, marked untested.
    HeltecV4R8,
    /// Seeed SenseCAP T1000-E tracker (nRF52840, LR1110 radio with GNSS and WiFi scanning; S140
    /// 7.3.0 and a UF2 bootloader with the app at 0x27000, no external flash). Released (tested on
    /// hardware as a companion). Its bootloader names the board `T1000-E` but also says
    /// `Seeed`, like the XIAO nRF52840's, at the same flash base: the flash rules tell them apart
    /// by the word `t1000` (`em-backup`'s family words).
    SeeedT1000e,
    /// LilyGo T-Beam 1W (ESP32-S3-WROOM-1 N16R8: 16 MB flash, 8 MB octal PSRAM; an SX1262 behind
    /// a 1 W PA, a PA fan and thermistor; native USB-Serial-JTAG). Released (tested on hardware as a
    /// companion).
    LilygoTbeam1w,
    /// Seeed SenseCAP Solar Node P1 (nRF52840, SX1262 with an RXEN line, L76KB GNSS, 2 MB QSPI
    /// flash; S140 7.3.0 and a UF2 bootloader with the app at 0x27000, like the XIAO nRF52840's).
    /// Released, marked untested.
    SeeedSensecapSolar,
    /// Heltec Mesh Node T114 (nRF52840, SX1262, GNSS; S140 6.1.1, app at 0x26000), headless (the
    /// ST7789 stays unpowered). Released, marked untested. Its Heltec bootloader names the board
    /// `HT-n5262`, not `Heltec`.
    HeltecT114,
    /// Seeed Wio Tracker L1 (nRF52840, SX1262 with an RXEN line, L76KB GNSS, 2 MB QSPI flash; S140
    /// 7.3.0, app at 0x27000), headless. Released, marked untested. Not the L1 1W.
    SeeedWioTrackerL1,
    /// RAK WisMesh Tag (nRF52840, SX1262, AT6558R GNSS; S140 6.1.1, app at 0x26000). Released,
    /// marked untested. Its bootloader's Board-ID is `WisMesh-Tag`, its drive label `RAK4631`.
    RakWismeshTag,
    /// B&Q Station G2 (ESP32-S3-WROOM-1 N16R8: 16 MB flash, 8 MB octal PSRAM; an SX1262 behind a
    /// PA of up to about 35 dBm; native USB-Serial-JTAG). Released, marked untested.
    StationG2,
    /// LilyGo T-Beam Supreme with the SX1262 (ESP32-S3FN8: 8 MB flash, no embedded PSRAM; an
    /// AXP2101 power chip; native USB-Serial-JTAG). Released, marked untested. The LR1121 version
    /// is not supported.
    LilygoTbeamSupreme,
    /// Elecrow ThinkNode M3 (nRF52840, LR1110 radio, NMEA GNSS, no screen; S140 6.1.1, app at
    /// 0x26000). Released, marked untested. Its stock bootloader's Board-ID is not known.
    ElecrowThinkNodeM3,
    /// Elecrow ThinkNode M1 (nRF52840, SX1262, 200x200 e-paper, GPS, buzzer, 2 MB QSPI flash;
    /// S140 6.1.1, app at 0x26000). Released, marked untested. Its stock bootloader's Board-ID is
    /// not known.
    ElecrowThinkNodeM1,
    /// LilyGo T-Echo Lite (nRF52840, SX1262, 192x176 e-paper, optional GPS module; S140 6.1.1,
    /// app at 0x26000). Released, marked untested. Not the T-Echo: other pins, another screen.
    LilygoTechoLite,
}

impl Board {
    /// Whether the firmware can read the board's battery. The server images of the others take no
    /// part in the low-battery mode (see `image::features`).
    pub const fn reads_battery(self) -> bool {
        !matches!(self, Board::XiaoEsp32s3 | Board::Rak3112 | Board::StationG2)
    }

    /// The board's own fail limit in bytes, in place of its chip's ([`Chip::fail_bytes`]); `None`
    /// for the chip's. The LilyGo T-Deck (16 MB flash, its own partition table) fails at its
    /// smaller OTA slot, `ota_1` (0x7BC000 in `fw-esp/partitions/lilygo_tdeck.csv`): its image
    /// carries the display UI, BLE and the WiFi driver, larger than the XIAO's `ota_1`, and it is
    /// never installed on another board (its app descriptor names the board).
    pub const fn fail_bytes(self) -> Option<u32> {
        match self {
            Board::LilygoTdeck => Some(0x7B_C000),
            _ => None,
        }
    }

    /// Every board, in table order.
    pub const ALL: [Board; 25] = [
        Board::Xiao,
        Board::HeltecT1,
        Board::Rak3401,
        Board::Techo,
        Board::Xiao54,
        Board::Xiao54Lr2021,
        Board::XiaoEsp32s3,
        Board::Rak3112,
        Board::Rak4631,
        Board::LilygoTdeck,
        Board::HeltecT096,
        Board::HeltecV3,
        Board::HeltecV4,
        Board::HeltecV4R8,
        Board::SeeedT1000e,
        Board::LilygoTbeam1w,
        Board::SeeedSensecapSolar,
        Board::HeltecT114,
        Board::SeeedWioTrackerL1,
        Board::RakWismeshTag,
        Board::StationG2,
        Board::LilygoTbeamSupreme,
        Board::ElecrowThinkNodeM3,
        Board::ElecrowThinkNodeM1,
        Board::LilygoTechoLite,
    ];

    /// Canonical command-line name.
    pub const fn name(self) -> &'static str {
        match self {
            Board::Xiao => "xiao-nrf52840",
            Board::HeltecT1 => "heltec-t1",
            Board::Rak3401 => "rak3401-1w",
            Board::Techo => "lilygo-techo",
            Board::Xiao54 => "xiao-nrf54l15",
            Board::Xiao54Lr2021 => "ablabs-xiao-nrf54l15-lr2021",
            Board::XiaoEsp32s3 => "xiao-esp32s3",
            Board::Rak3112 => "rak3112",
            Board::Rak4631 => "rak4631",
            Board::LilygoTdeck => "lilygo-tdeck",
            Board::HeltecT096 => "heltec-t096",
            Board::SeeedT1000e => "seeed-t1000e",
            Board::HeltecV3 => "heltec-v3",
            Board::HeltecV4 => "heltec-v4",
            Board::HeltecV4R8 => "heltec-v4r8",
            Board::LilygoTbeam1w => "lilygo-tbeam-1w",
            Board::SeeedSensecapSolar => "seeed-sensecap-solar",
            Board::HeltecT114 => "heltec-t114",
            Board::SeeedWioTrackerL1 => "seeed-wio-tracker-l1",
            Board::RakWismeshTag => "rak-wismesh-tag",
            Board::StationG2 => "station-g2",
            Board::LilygoTbeamSupreme => "lilygo-tbeam-supreme",
            Board::ElecrowThinkNodeM3 => "elecrow-thinknode-m3",
            Board::ElecrowThinkNodeM1 => "elecrow-thinknode-m1",
            Board::LilygoTechoLite => "lilygo-techo-lite",
        }
    }

    /// The board's release status. The match is exhaustive: a new board must pick one.
    pub const fn status(self) -> BoardStatus {
        match self {
            Board::Xiao
            | Board::HeltecT1
            | Board::Rak3401
            | Board::Techo
            | Board::Xiao54
            | Board::XiaoEsp32s3
            | Board::HeltecT096
            | Board::Rak4631
            | Board::SeeedT1000e
            | Board::LilygoTbeam1w
            | Board::LilygoTdeck => BoardStatus::Released,
            Board::Rak3112
            | Board::HeltecV3
            | Board::HeltecV4
            | Board::HeltecV4R8
            | Board::SeeedSensecapSolar
            | Board::HeltecT114
            | Board::SeeedWioTrackerL1
            | Board::RakWismeshTag
            | Board::StationG2
            | Board::LilygoTbeamSupreme
            | Board::ElecrowThinkNodeM3
            | Board::ElecrowThinkNodeM1
            | Board::LilygoTechoLite => BoardStatus::Untested,
            Board::Xiao54Lr2021 => BoardStatus::Unreleased,
        }
    }

    /// Human-readable board name, for release notes and the web flasher.
    pub const fn title(self) -> &'static str {
        match self {
            Board::Xiao => "Seeed XIAO nRF52840",
            Board::HeltecT1 => "Heltec Mesh Node T1",
            Board::Rak3401 => "RAK3401 1 W",
            Board::Techo => "LilyGo T-Echo",
            Board::Xiao54 => "Seeed XIAO nRF54L15",
            Board::Xiao54Lr2021 => "AB Labs XIAO LR2021 carrier",
            Board::XiaoEsp32s3 => "Seeed XIAO ESP32-S3",
            Board::Rak3112 => "RAK3112",
            Board::Rak4631 => "RAK4631 WisBlock",
            Board::LilygoTdeck => "LilyGo T-Deck",
            Board::HeltecT096 => "Heltec Mesh Node T096",
            Board::HeltecV3 => "Heltec WiFi LoRa 32 V3",
            Board::HeltecV4 => "Heltec WiFi LoRa 32 V4",
            Board::HeltecV4R8 => "Heltec WiFi LoRa 32 V4-R8",
            Board::SeeedT1000e => "Seeed T1000-E",
            Board::LilygoTbeam1w => "LilyGo T-Beam 1W",
            Board::SeeedSensecapSolar => "Seeed SenseCAP Solar Node P1",
            Board::HeltecT114 => "Heltec Mesh Node T114",
            Board::SeeedWioTrackerL1 => "Seeed Wio Tracker L1",
            Board::RakWismeshTag => "RAK WisMesh Tag",
            Board::StationG2 => "B&Q Station G2",
            Board::LilygoTbeamSupreme => "LilyGo T-Beam Supreme",
            Board::ElecrowThinkNodeM3 => "Elecrow ThinkNode M3",
            Board::ElecrowThinkNodeM1 => "Elecrow ThinkNode M1",
            Board::LilygoTechoLite => "LilyGo T-Echo Lite",
        }
    }

    /// Firmware ID of the SoftDevice the board's bootloader carries (`sd_req` of the legacy DFU
    /// package); `None` for boards without a SoftDevice DFU path (nRF54 and ESP32-S3).
    pub const fn sd_fwid(self) -> Option<u16> {
        match self {
            // s140 6.1.1
            Board::Rak3401
            | Board::Rak4631
            | Board::HeltecT1
            | Board::HeltecT096
            | Board::HeltecT114
            | Board::RakWismeshTag
            | Board::ElecrowThinkNodeM3
            | Board::ElecrowThinkNodeM1
            | Board::LilygoTechoLite
            | Board::Techo => Some(0x00B6),
            // s140 7.3.0
            Board::Xiao
            | Board::SeeedT1000e
            | Board::SeeedSensecapSolar
            | Board::SeeedWioTrackerL1 => Some(0x0123),
            Board::Xiao54
            | Board::Xiao54Lr2021
            | Board::XiaoEsp32s3
            | Board::Rak3112
            | Board::LilygoTdeck
            | Board::HeltecV3
            | Board::HeltecV4
            | Board::HeltecV4R8
            | Board::LilygoTbeam1w
            | Board::StationG2
            | Board::LilygoTbeamSupreme => None,
        }
    }

    /// Short command-line alias.
    pub const fn alias(self) -> &'static str {
        match self {
            Board::Xiao => "xiao",
            Board::HeltecT1 => "t1",
            Board::Rak3401 => "rak",
            Board::Techo => "techo",
            Board::Xiao54 => "xiao54",
            Board::Xiao54Lr2021 => "xiao54lr",
            Board::XiaoEsp32s3 => "xiaos3",
            // No short alias: `rak` is the RAK3401's, and the two share a bootloader identity.
            Board::Rak3112 => "rak3112",
            Board::Rak4631 => "rak4631",
            Board::LilygoTdeck => "tdeck",
            Board::HeltecT096 => "t096",
            Board::HeltecV3 => "hv3",
            Board::HeltecV4 => "hv4",
            Board::HeltecV4R8 => "hv4r8",
            Board::SeeedT1000e => "t1000e",
            Board::LilygoTbeam1w => "tbeam1w",
            Board::SeeedSensecapSolar => "solar-p1",
            Board::HeltecT114 => "t114",
            Board::SeeedWioTrackerL1 => "wio-l1",
            Board::RakWismeshTag => "wismesh-tag",
            Board::StationG2 => "g2",
            Board::LilygoTbeamSupreme => "tbeams3",
            Board::ElecrowThinkNodeM3 => "m3",
            Board::ElecrowThinkNodeM1 => "m1",
            Board::LilygoTechoLite => "techo-lite",
        }
    }

    /// Whether the board's probe must be named with `--serial`, with no default probe.
    ///
    /// The default probe (`NRF54_PROBE`, else the maintainers' test probe) sits on the SX1262
    /// XIAO nRF54L15. The LR2021 carrier has other radio wiring: an image flashed to the wrong
    /// one drives pins against the other radio's outputs (an SX1262 image drives P2.01 as SCK
    /// into the LR2021 carrier's DIO8). So flash, backup, restore and recover on it never guess.
    pub const fn requires_probe_serial(self) -> bool {
        matches!(self, Board::Xiao54Lr2021)
    }

    /// The chip the board carries.
    pub const fn chip(self) -> Chip {
        match self {
            Board::Xiao54 | Board::Xiao54Lr2021 => Chip::Nrf54l15,
            Board::XiaoEsp32s3
            | Board::Rak3112
            | Board::LilygoTdeck
            | Board::HeltecV3
            | Board::HeltecV4
            | Board::HeltecV4R8
            | Board::LilygoTbeam1w
            | Board::StationG2
            | Board::LilygoTbeamSupreme => Chip::Esp32s3,
            _ => Chip::Nrf52840,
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

/// What an image does. The first eight are shipped roles; `Maint` and `Wipe` are tool images;
/// the last two are bring-up tests.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Role {
    /// Companion radio.
    Companion,
    /// Repeater.
    Repeater,
    /// Room server.
    RoomServer,
    /// Repeater with the broker uplink add-on (ESP32-S3 only). The same node role as
    /// [`Role::Repeater`] (see [`Role::base`]); a distinct image.
    RepeaterUplink,
    /// Room server with the broker uplink add-on (ESP32-S3 only); see [`Role::RepeaterUplink`].
    RoomServerUplink,
    /// Repeater with the RS-232 (3.3 V UART) bridge. The same node role as [`Role::Repeater`].
    RepeaterBridgeRs232,
    /// Repeater with the ESP-NOW bridge (ESP32-S3 only). The same node role as
    /// [`Role::Repeater`].
    RepeaterBridgeEspnow,
    /// Sensor node.
    Sensor,
    /// KISS modem.
    Kiss,
    /// Observer: receives only and publishes every packet over WiFi to an MQTT broker
    /// (ESP32-S3 only).
    Observer,
    /// The backup and restore server: a tool image flashed in place of a node, never a node.
    Maint,
    /// The wipe image: a tool image flashed in place of a node that erases its identity,
    /// contacts and bonds, then drops to the UF2 bootloader. Never a node.
    Wipe,
    /// Hardware bring-up image.
    Bringup,
    /// On-target P-256 known-answer test.
    P256Selftest,
}

impl Role {
    const ALL: [Role; 14] = [
        Role::Companion,
        Role::Repeater,
        Role::RoomServer,
        Role::RepeaterUplink,
        Role::RoomServerUplink,
        Role::RepeaterBridgeRs232,
        Role::RepeaterBridgeEspnow,
        Role::Sensor,
        Role::Kiss,
        Role::Observer,
        Role::Maint,
        Role::Wipe,
        Role::Bringup,
        Role::P256Selftest,
    ];

    /// Canonical command-line name.
    pub const fn name(self) -> &'static str {
        match self {
            Role::Companion => "companion",
            Role::Repeater => "repeater",
            Role::RoomServer => "room-server",
            Role::RepeaterUplink => "repeater-uplink",
            Role::RoomServerUplink => "room-server-uplink",
            Role::RepeaterBridgeRs232 => "repeater-bridge-rs232",
            Role::RepeaterBridgeEspnow => "repeater-bridge-espnow",
            Role::Sensor => "sensor",
            Role::Kiss => "kiss",
            Role::Observer => "observer",
            Role::Maint => "maint",
            Role::Wipe => "wipe",
            Role::Bringup => "bringup",
            Role::P256Selftest => "p256-selftest",
        }
    }

    /// Looks a role up by name; `_` and `-` are interchangeable. `room-uplink` is a short name of
    /// `room-server-uplink`.
    pub fn parse(s: &str) -> Option<Role> {
        let s = s.replace('_', "-");
        let s = if s == "room-uplink" {
            "room-server-uplink"
        } else {
            &s
        };
        Role::ALL.into_iter().find(|r| r.name() == s)
    }

    /// The node role the firmware runs, which is what an OTA package names: the uplink and
    /// bridge images run the repeater and room-server roles, so a node switches between the
    /// plain, the uplink and the bridge images of a role over the air.
    pub const fn base(self) -> Role {
        match self {
            Role::RepeaterUplink | Role::RepeaterBridgeRs232 | Role::RepeaterBridgeEspnow => {
                Role::Repeater
            }
            Role::RoomServerUplink => Role::RoomServer,
            other => other,
        }
    }

    /// Whether the image runs a server role: a repeater, a room server (each with its uplink and
    /// bridge images) or a sensor.
    pub const fn is_server(self) -> bool {
        matches!(
            self.base(),
            Role::Repeater | Role::RoomServer | Role::Sensor
        )
    }

    /// Whether the image is a repeater with a bridge (`repeater-bridge-*`).
    pub const fn is_bridge(self) -> bool {
        matches!(self, Role::RepeaterBridgeRs232 | Role::RepeaterBridgeEspnow)
    }

    /// Bring-up and self-test roles are never shipped and keep their own log set.
    pub const fn is_dev(self) -> bool {
        matches!(self, Role::Bringup | Role::P256Selftest)
    }

    /// Tool images are built with the nRF52840 set but are not node firmware: they are never
    /// counted as shipped nodes, and the flash tooling names them as tools.
    pub const fn is_tool(self) -> bool {
        matches!(self, Role::Maint | Role::Wipe)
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

/// A per-image `fw-nrf` or `fw-esp` Cargo feature. This table is the only place that chooses them; `xtask` adds
/// the chip feature, the low-battery feature and the log features (see `image::features`) and nothing
/// else. `off-after-unplug` is a
/// bench feature that no row uses; add a variant here if a row ever needs it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Feature {
    /// Driver for the external QSPI flash (`/ext`).
    Qspi,
    /// Screen and UI.
    Display,
    /// SSD1681 e-paper in place of the TFT; implies `display` in `fw-nrf`.
    Epd,
    /// The 192x176 e-paper of the T-Echo Lite instead of the 200x200 one; implies `epd` in
    /// `fw-nrf`.
    Epd192x176,
    /// GPS receiver.
    Gps,
    /// On-target P-256 known-answer test.
    P256Selftest,
    /// The WiFi station, TCP/IP, SNTP and TLS of `fw-esp` (the broker uplink of the observer
    /// and the `*-uplink` images; implies `ota` there: their upload page runs on the station).
    Wifi,
    /// WiFi OTA updates of `fw-esp` through its hotspot, `fw-esp` feature `ota-ap` (the
    /// companion, repeater and room-server images; not the observer and the `*-uplink` images,
    /// whose upload page runs on their station: [`Feature::Wifi`] alone has that).
    Ota,
    /// The LR2021 radio driver in place of the SX126x one (`fw-nrf`, nRF54L15 only: the AB Labs
    /// XIAO LR2021 carrier).
    Lr2021,
    /// The repeater's RS-232 bridge on a UART (`fw-nrf` and `fw-esp`).
    Rs232Bridge,
    /// The repeater's ESP-NOW bridge (`fw-esp`; implies `ota-ap`, the hotspot, there).
    EspnowBridge,
    /// The environment sensors (`fw-nrf`, `env-sensors`: the RAK4631 and Wio Tracker L1 images).
    EnvSensors,
    /// The LR1110 radio driver in place of the SX126x one (`fw-nrf`, nRF52840: the Seeed
    /// T1000-E and the Elecrow ThinkNode M3).
    Lr1110,
    /// The companion's WiFi station and TCP companion port next to BLE (`fw-esp`
    /// `companion-wifi`; the XIAO ESP32-S3 companion).
    CompanionWifi,
    /// The T-Deck's display, keyboard and trackball, and the SPI bus the display shares with the
    /// radio (`fw-esp` `tdeck-ui`; the T-Deck companion only).
    TdeckUi,
    /// Bench only: the T-Deck UI redrawing the whole screen without pause (`fw-esp` `ui-stress`,
    /// which includes `tdeck-ui`, `dev-stats` and `verbose-logs`). Only the debug-only
    /// `lilygo_tdeck_ui_stress` row has it: never shipped, released or signed.
    UiStress,
    /// The handheld's on-demand WiFi next to BLE, its update controller and its live WPA2 update
    /// hotspot (`fw-esp` `handheld-hotspot`, which includes `handheld-ota`, `tdeck-ui` and the
    /// upload page's `ota`, but not the rebooting OTA hotspot `ota-ap`; the T-Deck companion
    /// only).
    HandheldOta,
    /// Lua apps from the microSD card (`fw-esp` `lua-apps`; the T-Deck companion only). Without
    /// the console that opens built-in test apps, which is `lua-bench`: never in this table.
    LuaApps,
    /// Automatic light sleep between events (`fw-esp` `light-sleep`; the ESP32-S3 repeater, room
    /// server and sensor images), gated at run time by the stored `powersaving` setting.
    LightSleep,
    /// The PA fan control and its commands (`fw-esp` `pa-fan`; every LilyGo T-Beam 1W image, and
    /// no other).
    PaFan,
    /// The drive setting of an SX1262 with a PA behind it (`fw-esp` `external-pa`; every B&Q
    /// Station G2 image. The T-Beam 1W's get it through `pa-fan`).
    ExternalPa,
    /// The AXP2101 power chip (`fw-esp` `axp2101`; every LilyGo T-Beam Supreme image, and no
    /// other: without it the radio has no supply).
    Axp2101,
}

impl Feature {
    /// The `fw-nrf` (or, for [`Feature::Wifi`], [`Feature::Ota`], [`Feature::EspnowBridge`] and
    /// [`Feature::CompanionWifi`], `fw-esp`) Cargo feature name.
    pub const fn name(self) -> &'static str {
        match self {
            Feature::Qspi => "qspi",
            Feature::Display => "display",
            Feature::Epd => "epd",
            Feature::Epd192x176 => "epd-192x176",
            Feature::Gps => "gps",
            Feature::P256Selftest => "p256-selftest",
            Feature::Wifi => "wifi",
            Feature::Ota => "ota-ap",
            Feature::Lr2021 => "lr2021",
            Feature::Rs232Bridge => "rs232-bridge",
            Feature::EspnowBridge => "espnow-bridge",
            Feature::EnvSensors => "env-sensors",
            Feature::Lr1110 => "lr1110",
            Feature::CompanionWifi => "companion-wifi",
            Feature::TdeckUi => "tdeck-ui",
            Feature::UiStress => "ui-stress",
            Feature::HandheldOta => "handheld-hotspot",
            Feature::LuaApps => "lua-apps",
            Feature::LightSleep => "light-sleep",
            Feature::PaFan => "pa-fan",
            Feature::ExternalPa => "external-pa",
            Feature::Axp2101 => "axp2101",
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
    /// Whether the image goes into the release assets. A shipped image of an unreleased board
    /// (the LR2021 carrier) is built but not released.
    pub release: bool,
}

const fn img(
    board: Board,
    role: Role,
    bin: &'static str,
    features: &'static [Feature],
    base: u32,
    target_kib: u32,
) -> Image {
    Image {
        board,
        role,
        bin,
        chip: board.chip(),
        features,
        base,
        target_kib,
        shipped: !role.is_dev() && !role.is_tool(),
        // Images of an unreleased board (the LR2021 carrier) are dev and test only; untested
        // boards are released, marked as such. So are the observer images until `OBSERVER_RELEASED`, the `*-uplink` images until
        // `UPLINK_RELEASED` and the `repeater-bridge-*` images until `BRIDGE_RELEASED`.
        release: !role.is_dev()
            && !role.is_tool()
            && board.status().releasable()
            && (OBSERVER_RELEASED || !matches!(role, Role::Observer))
            && (UPLINK_RELEASED || !matches!(role, Role::RepeaterUplink | Role::RoomServerUplink))
            && (BRIDGE_RELEASED || !role.is_bridge()),
    }
}

const XIAO_BASE: u32 = 0x27000;
const S140V6_BASE: u32 = 0x26000;
/// The `ota_0` partition of the ESP32-S3 tables (where a USB flash writes the image).
const ESP_BASE: u32 = 0x10000;
/// Warn target (KiB) of the ESP32-S3 companion: 1188 KiB with WiFi OTA (the first full build
/// without it was 793 KiB). The BLE controller and the WiFi driver blobs with the TCP/IP stack
/// (about 380 KiB, for the OTA hotspot) dominate it. ZephCore's XIAO ESP32-S3 companion, which
/// updates over BLE (MCUmgr), is about 778 KiB. Raised from 1192 to 1204 KiB for ZephCore's GATT
/// table (Service Changed with its per-bond state, PPCP, Device Information): about 11 KiB, most
/// of it the larger BLE connection task the Xtensa build inlines. Lowered from 1204 to 1150 KiB
/// with opt-level "z" for most crates (the BLE host stays at "s", which is smaller for it):
/// measured 1146 KiB, from 1163 KiB. Raised from 1150 to 1184 KiB for find me, the damaged-packet
/// recovery and the fast-connection request merged since (about 33 KiB at "s" on their own
/// branch): measured 1179 KiB with opt-level "z", against 1197 KiB without it. Raised from 1184
/// to 1186 KiB for MeshCore 1.19 (the UTF-8 text rule, `ble.name`, `gps once|firstfix|fix_stats`
/// and the other companion CLI forms): measured 1184.5 KiB (1,212,880 bytes). Raised from 1186
/// to 1228 KiB for the companion's WiFi (feature `companion-wifi`), which belongs in the normal
/// companion image rather than a separate one: the station loop, the DHCP client, esp-radio's
/// BLE/WiFi coexistence, the PSRAM driver and the TCP companion port (no TLS). Measured 1226.5 KiB
/// (1,255,952 bytes) with MeshCore 1.19. Raised from 1228 to 1232 KiB for the batched `adv_blobs`
/// writes (the changed-record set, its one-pass write and the flush before a halt): about 3.1 KB.
/// Raised from 1232 to 1236 KiB for replies routed to the app that asked (ZephCore 1.19: the reply
/// target through the nested USB/BLE/TCP fan-out, copies where they fit, the pinned contact
/// dump): 1,680 bytes, measured 1,262,688 bytes against 1,261,008 before. Raised from 1236 to
/// 1237 KiB for ZephCore 1.19's route hold and flooded ACK of a repeated message (the two
/// eight-entry tables, the route and wait in the ACK table, the path-return check): 656 bytes,
/// measured 1,266,176 bytes against 1,265,520 before (built with the CI stand-in OTA key).
/// Raised from 1237 to 1245 KiB for ZephCore 1.19.1's contacts chunk files, which keep a node's
/// whole contact list when it moves between ZephCore 1.19.1 and EmberMesh: the chunk load, the
/// changed-chunk save and the power-cut-safe conversion of ZephCore's single `contacts3`, about
/// 9.2 KB on this image, measured 1,274,864 bytes against 1,265,680 before (CI stand-in key).
/// The split-layout conversion of the nRF development builds is compiled out here.
/// Raised from 1245 to 1246 KiB for ZephCore 1.18.3's clock slew (the slewing wall clock, the
/// 64-bit arithmetic of its 1/12 rate and the `time`/`clock sync` replies, about 0.7 KiB): measured
/// 1,275,312 bytes against 1,274,656 before (built with the CI stand-in OTA key).
/// Raised from 1246 to 1247 KiB for ZephCore 1.19.1's `prefs.json`: `fwd_filter` is now always
/// written, and the Radiacode `rad`/`rad_int` settings are kept and saved so a node moved from
/// ZephCore and back loses none: measured 1,276,112 bytes (CI stand-in key).
/// Raised from 1247 to 1248 KiB for the battery reading of the Heltec boards: the RNG's ADC lend
/// path (the RNG gives ADC1 to the battery task for a reading) is compiled on every board, with
/// the board spec's battery field: measured 1,277,056 bytes against 1,276,496 before (CI stand-in
/// key, the XIAO ESP32-S3 companion).
/// The RAK3112 companion has the same features (BLE, the OTA hotspot and the companion's WiFi: both
/// boards have the 8 MB PSRAM), so it shares this target: its first build measured 1,265,808 bytes
/// (1236 KiB) with the CI stand-in key, 1,277,088 bytes with the battery reading's shared code.
/// Raised from 1248 to 1249 KiB for the retained clock keeping a restored GPS time unvouched through boot (the mark recorded before the clock is set, and the sink told each set's source): the XIAO ESP32-S3 companion 1,278,128 bytes keyed
/// against 1,277,840 before (+288), the RAK3112's 1,278,208 against 1,277,920.
/// Raised from 1249 to 1250 KiB for `wifi.keyexport` (the opt-in for the key
/// export over WiFi: its command, replies and prefs key):
/// 1,279,696 bytes keyed against 1,278,704 before (+992), the RAK3112 companion.
/// Raised from 1250 to 1251 KiB for the contact dump that waits for room in the TCP queue (the
/// room check through the link fan-out, the wake when the queue drains): the XIAO's 1,280,032
/// bytes keyed against 1,279,680 before (+352), the RAK3112's 1,280,128 against 1,279,760 (+368).
/// Raised from 1,251 to 1,253 KiB for the radio preset checks (each radio's own frequency range,
/// transmit kept off after a refused preset): `rak3112_companion` 1,282,192 bytes keyed.
/// Raised from 1,253 to 1,254 KiB for the second TCP socket that lets an app's new connection
/// replace a quiet one from its address: `rak3112_companion` 1,283,408 bytes keyed
/// against 1,282,192.
/// Raised from 1,254 to 1,255 KiB for the smoltcp patch that sends a TCP reset when the
/// neighbor is unknown: `rak3112_companion` 1,284,480 bytes keyed against 1,283,936.
/// Raised from 1255 to 1261 KiB for ZephCore 1.19.1's listen-before-talk rework, the limits on
/// forwards and the radio settings retry: `rak3112_companion` 1,290,544
/// bytes keyed against 1,284,496 in CI before it (+6,048).
/// Raised from 1,261 to 1,266 KiB for the fixes of the 1.19.0.1 review, all of them merged:
/// `rak3112_companion` 1,295,792 bytes keyed against 1,290,400 in CI before them (+5,392).
/// Raised from 1,266 to 1,273 KiB for the radio health check: `rak3112_companion` 1,298,192 bytes
/// keyed against 1,290,416 in CI before it (+7,776), and up to 1,302,608 with the other fixes of
/// the 1.19.0.1 review.
/// Raised from 1,273 to 1,274 KiB for the v1.19.0.1 release build: `rak3112_companion` 1,303,248
/// bytes in CI, and a release build was 336 larger in v1.19.0.1-rc.8, which would be 32 over.
/// Raised from 1,274 to 1,275 KiB for the fixes of ZephCore 1.19.2 (long-path and uncut replies,
/// checked `set` values, the offline queue): `xiao_esp32s3_companion` 1,304,432 bytes keyed against
/// 1,303,488 before (+944). A release build can be 400 bytes larger.
/// Raised from 1,275 to 1,278 KiB for ZephCore 1.19.2's radio changes (recalibration on temperature
/// drift, the paused backoff, one resend): `xiao_esp32s3_companion` 1,308,016 bytes keyed against
/// 1,304,528 before (+3,488). A release build can be 400 bytes larger.
/// Raised from 1,278 to 1,279 KiB for low-battery mode (`lowbatt` and `eco`, the shared deep-sleep
/// code): `xiao_esp32s3_companion` 1,308,576 bytes keyed against 1,308,016 before (+560). A release
/// build can be 400 bytes larger.
const ESP_COMPANION_TARGET: u32 = 1279;
// The Heltec WiFi LoRa 32 targets (KiB): each is the largest image it covers, measured with the
// battery reading in and the CI stand-in OTA key, rounded up to the next KiB. The V3's images are
// larger than the V4's, so the two boards have targets of their own; the V4-R8 shares the V4's but
// for its companion.
/// Warn target (KiB) of the Heltec V3 companion: BLE and the OTA hotspot, without the companion's
/// WiFi (the V3's ESP32-S3FN8 has no PSRAM for it). Measured 1,246,640 bytes (1217.4 KiB).
/// Raised from 1218 to 1219 KiB for ZephCore 1.18.3's GPS guard keys in `prefs.json` (`gps.fence`, `gps.guard`: read, sanitised and written on every board so a file keeps them) and the larger `NodePrefs` they make: 128 bytes, measured 1,247,408 bytes
/// against 1,247,280 before (CI stand-in key; that was already 48 bytes over 1218 KiB).
/// Raised from 1219 to 1220 KiB for the mesh time sync's vouch cutoff and the advert hold's end:
/// 1,248,288 bytes keyed against 1,247,904 before both (+272, then +112).
/// Raised from 1220 to 1221 KiB for the contact dump's own room check through the link fan-out:
/// 1,249,296 bytes keyed against 1,249,232 before (+64).
/// Raised from 1,221 to 1,222 KiB for the radio preset checks (each radio's own frequency range,
/// transmit kept off after a refused preset): `heltec_v3_companion` 1,251,136 bytes keyed.
/// Raised from 1,222 to 1,223 KiB for telling a companion app from the one it replaced
/// (sync state and contact dump): `heltec_v3_companion` 1,251,520 bytes keyed.
/// Raised from 1223 to 1229 KiB for ZephCore 1.19.1's listen-before-talk rework, the limits on
/// forwards and the radio settings retry: `heltec_v3_companion` 1,257,568
/// bytes keyed against 1,251,712 in CI before it (+5,856).
/// Raised from 1,229 to 1,231 KiB for the fixes of the 1.19.0.1 review, all of them merged:
/// `heltec_v3_companion` 1,260,080 bytes keyed against 1,257,424 in CI before them (+2,656).
/// Raised from 1,231 to 1,238 KiB for the radio health check: `heltec_v3_companion` 1,265,440 bytes
/// keyed against 1,257,424 in CI before it (+8,016), and up to 1,267,152 with the other fixes of
/// the 1.19.0.1 review.
/// Raised from 1,238 to 1,239 KiB for the v1.19.0.1 release build: `heltec_v3_companion` 1,267,648
/// bytes in CI, and a release build was 64 larger in v1.19.0.1-rc.8, which left nothing.
/// Raised from 1,239 to 1,240 KiB for the fixes of ZephCore 1.19.2 (long-path and uncut replies,
/// checked `set` values, the offline queue): `heltec_v3_companion` 1,268,352 bytes keyed against
/// 1,267,664 before (+688). A release build can be 400 bytes larger.
/// Raised from 1,240 to 1,243 KiB for ZephCore 1.19.2's radio changes (recalibration on temperature
/// drift, the paused backoff, one resend): `heltec_v3_companion` 1,272,064 bytes keyed against
/// 1,268,416 before (+3,648). A release build can be 400 bytes larger.
/// Raised from 1,243 to 1,244 KiB for low-battery mode (`lowbatt` and `eco`, the shared deep-sleep
/// code): `heltec_v3_companion` 1,273,408 bytes keyed against 1,272,064 before (+1,344). A release
/// build can be 400 bytes larger.
const HELTEC_V3_COMPANION_TARGET: u32 = 1244;
/// Warn target (KiB) of the Heltec V4 companion: BLE and the OTA hotspot, without the companion's
/// WiFi (the V4's 2 MB quad PSRAM is too small for it). Measured 1,241,152 bytes (1212.1 KiB)
/// with the transmit-start signal and the fan prefs keys every board now carries.
/// Raised from 1213 to 1214 KiB for `wifi.keyexport` (the opt-in for the key
/// export over WiFi: its command, replies and prefs key):
/// 1,242,848 bytes keyed against 1,241,888 before (+960).
/// Raised from 1214 to 1215 KiB for switching between an app and typed commands on a port without
/// DTR: 1,243,392 bytes keyed against 1,242,992 before (+400).
/// Raised from 1,215 to 1,216 KiB for the radio preset checks (each radio's own frequency range,
/// transmit kept off after a refused preset): `heltec_v4_companion` 1,245,072 bytes keyed.
/// Raised from 1,216 to 1,217 KiB for telling a companion app from the one it replaced (which left
/// it exactly at 1,216) and the smoltcp patch that sends a lost segment again at once:
/// `heltec_v4_companion` 1,245,232 bytes keyed.
/// Raised from 1217 to 1223 KiB for ZephCore 1.19.1's listen-before-talk rework, the limits on
/// forwards and the radio settings retry: `heltec_v4_companion` 1,251,360
/// bytes keyed against 1,245,392 in CI before it (+5,968).
/// Raised from 1,223 to 1,225 KiB for the fixes of the 1.19.0.1 review, all of them merged:
/// `heltec_v4_companion` 1,253,568 bytes keyed against 1,251,216 in CI before them (+2,352).
/// Raised from 1,225 to 1,232 KiB for the radio health check: `heltec_v4_companion` 1,259,184 bytes
/// keyed against 1,251,216 in CI before it (+7,968), and up to 1,260,608 with the other fixes of
/// the 1.19.0.1 review.
/// Raised from 1,232 to 1,233 KiB for the fixes of ZephCore 1.19.2 (long-path and uncut replies,
/// checked `set` values, the offline queue): `heltec_v4_companion` 1,262,016 bytes keyed against
/// 1,261,360 before (+656). A release build can be 400 bytes larger.
/// Raised from 1,233 to 1,237 KiB for ZephCore 1.19.2's radio changes (recalibration on temperature
/// drift, the paused backoff, one resend): `heltec_v4_companion` 1,265,760 bytes keyed against
/// 1,262,096 before (+3,664). A release build can be 400 bytes larger.
/// Raised from 1,237 to 1,238 KiB for low-battery mode (`lowbatt` and `eco`, the shared deep-sleep
/// code): `heltec_v4_companion` 1,266,864 bytes keyed against 1,265,760 before (+1,104). A release
/// build can be 400 bytes larger.
const HELTEC_V4_COMPANION_TARGET: u32 = 1238;
/// Warn target (KiB) of the Heltec V4-R8 companion: the XIAO's companion (BLE, the OTA hotspot and
/// the companion's WiFi on the 8 MB octal PSRAM) with the Heltec board code (the FEM probe and
/// switching, the eFuse PSRAM guard, the battery reading). Measured 1,282,528 bytes (1252.5 KiB),
/// over [`ESP_COMPANION_TARGET`], hence its own target.
/// Raised from 1253 to 1254 KiB for ZephCore 1.18.3's GPS guard keys in `prefs.json` (`gps.fence`, `gps.guard`: read, sanitised and written on every board so a file keeps them) and the larger `NodePrefs` they make: 144 bytes, measured 1,283,232 bytes
/// against 1,283,088 before (CI stand-in key; that was already 16 bytes over 1253 KiB).
/// Raised from 1254 to 1255 KiB for the mesh time sync's vouch cutoff and the advert hold's end:
/// 1,284,208 bytes keyed against 1,283,808 before both (+272, then +128).
/// Raised from 1255 to 1256 KiB for `wifi.keyexport` (the opt-in for the key
/// export over WiFi: its command, replies and prefs key):
/// 1,285,296 bytes keyed against 1,284,288 before (+1008).
/// Raised from 1256 to 1257 KiB for switching between an app and typed commands on a port without
/// DTR: 1,286,160 bytes keyed against 1,285,728 before (+432).
/// Raised from 1,257 to 1,258 KiB for the radio preset checks (each radio's own frequency range,
/// transmit kept off after a refused preset): `heltec_v4r8_companion` 1,287,744 bytes keyed.
/// Raised from 1,258 to 1,259 KiB for the second TCP socket that lets an app's new connection
/// replace a quiet one from its address: `heltec_v4r8_companion` 1,288,912 bytes keyed
/// against 1,287,744.
/// Raised from 1,259 to 1,260 KiB for telling a companion app from the one it replaced
/// (sync state and contact dump): `heltec_v4r8_companion` 1,289,440 bytes keyed.
/// Raised from 1260 to 1266 KiB for ZephCore 1.19.1's listen-before-talk rework, the limits on
/// forwards and the radio settings retry: `heltec_v4r8_companion` 1,295,440
/// bytes keyed against 1,290,032 in CI before it (+5,408).
/// Raised from 1,266 to 1,272 KiB for the fixes of the 1.19.0.1 review, all of them merged:
/// `heltec_v4r8_companion` 1,301,328 bytes keyed against 1,295,904 in CI before them (+5,424).
/// Raised from 1,272 to 1,278 KiB for the radio health check: `heltec_v4r8_companion` 1,303,744
/// bytes keyed against 1,295,904 in CI before it (+7,840), and up to 1,308,208 with the other fixes
/// of the 1.19.0.1 review.
/// Raised from 1,278 to 1,279 KiB for release builds, which were up to 400 bytes larger than CI's in
/// v1.19.0.1-rc.8: `heltec_v4r8_companion` 1,308,608 bytes there against 1,308,288 in CI (+320).
/// Raised from 1,279 to 1,280 KiB for the fixes of ZephCore 1.19.2 (long-path and uncut replies,
/// checked `set` values, the offline queue): `heltec_v4r8_companion` 1,309,920 bytes keyed against
/// 1,308,992 before (+928). A release build can be 400 bytes larger.
/// Raised from 1,280 to 1,284 KiB for ZephCore 1.19.2's radio changes (recalibration on temperature
/// drift, the paused backoff, one resend): `heltec_v4r8_companion` 1,313,696 bytes keyed against
/// 1,310,016 before (+3,680). A release build can be 400 bytes larger.
/// Raised from 1,284 to 1,285 KiB for low-battery mode (`lowbatt` and `eco`, the shared deep-sleep
/// code): `heltec_v4r8_companion` 1,314,656 bytes keyed against 1,313,696 before (+960). A release
/// build can be 400 bytes larger.
const HELTEC_V4R8_COMPANION_TARGET: u32 = 1285;
/// Warn target (KiB) of the Heltec V3 repeater and room server (WiFi OTA, as
/// the plain OTA target). Measured: the repeater 890,080 bytes (869.2 KiB), which sets it, the room
/// server 870,592 bytes (850.2 KiB).
/// Raised from 870 to 871 KiB for ZephCore 1.18.3's GPS guard keys in `prefs.json` (`gps.fence`, `gps.guard`: read, sanitised and written on every board so a file keeps them) and the larger `NodePrefs` they make: 144 bytes, the repeater 890,992 bytes
/// against 890,848 before (CI stand-in key).
/// Raised from 871 to 872 KiB for the mesh time sync's admission cap and vouch cutoff: the V3
/// repeater 892,160 bytes keyed against 891,776 (+384).
/// Raised from 872 to 874 KiB for the radio preset checks (each radio's own frequency range,
/// transmit kept off after a refused preset): `heltec_v3_repeater` 894,320 bytes keyed
/// against 892,496.
/// Raised from 874 to 878 KiB, the raises for ZephCore 1.19.1's listen-before-talk rework and
/// the limits on forwards added up: `heltec_v3_repeater` 898,896 bytes keyed
/// against 894,384.
/// Raised from 878 to 882 KiB for the fixes of the 1.19.0.1 review, all of them merged:
/// `heltec_v3_repeater` 902,016 bytes keyed against 897,888 in CI before them (+4,128).
/// Raised from 882 to 891 KiB for the radio health check: `heltec_v3_repeater` 909,184 bytes keyed
/// against 900,752 in CI before it (+8,432), and up to 911,920 with the other fixes of the 1.19.0.1
/// review.
/// Raised from 891 to 893 KiB for ZephCore 1.19.2's request filter (sweepers, the seven-day rule,
/// the new table file): `heltec_v3_repeater` 913,120 bytes keyed against 911,200 before (+1,920). A
/// release build can be 400 bytes larger.
/// Raised from 893 to 895 KiB for ZephCore 1.19.2's radio changes (recalibration on temperature
/// drift, the paused backoff, one resend): `heltec_v3_repeater` 916,000 bytes keyed against 913,120
/// before (+2,880). A release build can be 400 bytes larger.
/// Raised from 895 to 901 KiB for low-battery mode (`lowbatt` and `eco`, the shared deep-sleep
/// code): `heltec_v3_repeater` 921,600 bytes keyed against 916,000 before (+5,600). A release build
/// can be 400 bytes larger.
const HELTEC_V3_OTA_TARGET: u32 = 901;
/// Warn target (KiB) of the Heltec V4 and V4-R8 repeater and room server (WiFi OTA, as
/// the plain OTA target, plus the FEM code). Measured: the repeaters 883,904 bytes (V4, 863.2 KiB,
/// which sets it) and 883,520 bytes (V4-R8), the room servers 864,464 and 864,064 bytes.
/// Raised from 864 to 865 KiB for ZephCore 1.18.3's GPS guard keys in `prefs.json` (`gps.fence`, `gps.guard`: read, sanitised and written on every board so a file keeps them) and the larger `NodePrefs` they make: 272 bytes, the V4 repeater 884,800 bytes
/// against 884,528 before (CI stand-in key).
/// Raised from 865 to 866 KiB for the mesh time sync's vouch cutoff and the advert hold's end: the
/// V4 repeater 885,856 bytes keyed against 885,392 before both (+368, then +96).
/// Raised from 866 to 868 KiB for the radio preset checks (each radio's own frequency range,
/// transmit kept off after a refused preset): `heltec_v4_repeater` 888,208 bytes keyed
/// against 886,096.
/// Raised from 868 to 872 KiB, the raises for ZephCore 1.19.1's listen-before-talk rework and
/// the limits on forwards added up: `heltec_v4_repeater` 892,784 bytes keyed
/// against 888,160.
/// Raised from 872 to 873 KiB because the merge with the radio settings retry takes more than
/// the sum of both: `heltec_v4_repeater` 892,784 bytes keyed.
/// Raised from 873 to 876 KiB for the fixes of the 1.19.0.1 review, all of them merged:
/// `heltec_v4_repeater` 895,808 bytes keyed against 891,920 in CI before them (+3,888).
/// Raised from 876 to 885 KiB for the radio health check: `heltec_v4_repeater` 902,960 bytes keyed
/// against 894,592 in CI before it (+8,368), and up to 905,552 with the other fixes of the 1.19.0.1
/// review.
/// Raised from 885 to 887 KiB for ZephCore 1.19.2's request filter (sweepers, the seven-day rule,
/// the new table file): `heltec_v4_repeater` 906,960 bytes keyed against 905,024 before (+1,936). A
/// release build can be 400 bytes larger.
/// Raised from 887 to 889 KiB for ZephCore 1.19.2's radio changes (recalibration on temperature
/// drift, the paused backoff, one resend): `heltec_v4_repeater` 909,904 bytes keyed against 906,960
/// before (+2,944). A release build can be 400 bytes larger.
/// Raised from 889 to 895 KiB for low-battery mode (`lowbatt` and `eco`, the shared deep-sleep
/// code): `heltec_v4_repeater` 915,312 bytes keyed against 909,904 before (+5,408). A release build
/// can be 400 bytes larger.
const HELTEC_V4_OTA_TARGET: u32 = 895;
/// Warn target (KiB) of the Heltec V3 sensor and KISS modem (no WiFi, as [`ESP_TARGET`]).
/// Measured: the sensor 455,088 bytes (444.4 KiB), which sets it, the KISS modem 308,944 bytes
/// (301.7 KiB).
/// Raised from 445 to 446 KiB for ZephCore 1.18.3's GPS guard keys in `prefs.json` (`gps.fence`, `gps.guard`: read, sanitised and written on every board so a file keeps them) and the larger `NodePrefs` they make: 208 bytes, the sensor 455,888 bytes
/// against 455,680 before (CI stand-in key).
/// Raised from 446 to 447 KiB for the mesh time sync's admission cap and vouch cutoff: the V3
/// sensor 457,072 bytes keyed against 456,512 (+560).
/// Raised from 447 to 449 KiB for the radio preset checks (each radio's own frequency range,
/// transmit kept off after a refused preset): `heltec_v3_sensor` 459,200 bytes keyed
/// against 457,504.
/// Raised from 449 to 453 KiB, the raises for ZephCore 1.19.1's listen-before-talk rework and
/// the limits on forwards added up: `heltec_v3_sensor` 463,840 bytes keyed
/// against 458,896.
/// Raised from 453 to 454 KiB because the merge with the radio settings retry takes more than
/// the sum of both: `heltec_v3_sensor` 463,840 bytes keyed.
/// Raised from 454 to 456 KiB for the fixes of the 1.19.0.1 review, all of them merged:
/// `heltec_v3_sensor` 466,304 bytes keyed against 462,304 in CI before them (+4,000).
/// Raised from 456 to 466 KiB for the radio health check: `heltec_v3_sensor` 473,568 bytes keyed
/// against 465,296 in CI before it (+8,272), and up to 476,144 with the other fixes of the 1.19.0.1
/// review.
/// Raised from 466 to 468 KiB for ZephCore 1.19.2's radio changes (recalibration on temperature
/// drift, the paused backoff, one resend): `heltec_v3_sensor` 477,872 bytes keyed against 475,088
/// before (+2,784). A release build can be 400 bytes larger.
/// Raised from 468 to 472 KiB for low-battery mode (`lowbatt` and `eco`, the shared deep-sleep
/// code): `heltec_v3_sensor` 482,784 bytes keyed against 477,872 before (+4,912). A release build
/// can be 400 bytes larger.
const HELTEC_V3_TARGET: u32 = 472;
/// Warn target (KiB) of the Heltec V4 and V4-R8 sensor and KISS modem (no WiFi, as
/// [`ESP_TARGET`]). Measured: the sensors 449,296 bytes (V4, 438.8 KiB, which sets it) and
/// 448,960 bytes (V4-R8), the KISS modems 303,760 and 303,504 bytes.
/// Raised by 1 KiB for the unmountable-storage boot warning (about 0.2 KiB): the V4 sensor
/// 449,552 bytes keyed.
/// Raised from 440 to 441 KiB for the retained clock marking a GPS time not vouched for across a warm reset: the V4 sensor 450,608 bytes
/// keyed against 450,368 before (+240).
/// Raised from 441 to 442 KiB for keeping a held advert until it is queued and ending the advert
/// hold only on a mesh step the clock took: the V4 sensor 451,472 bytes keyed (112 bytes under
/// 441 KiB, less than local keyed builds come out under CI's).
/// Raised from 442 to 443 KiB for the radio preset checks (each radio's own frequency range,
/// transmit kept off after a refused preset): `heltec_v4_sensor` 453,376 bytes keyed
/// against 451,568.
/// Raised from 443 to 446 KiB, the raises for ZephCore 1.19.1's listen-before-talk rework and
/// the limits on forwards added up: `heltec_v4_sensor` 457,792 bytes keyed
/// against 452,944.
/// Raised from 446 to 448 KiB because the merge with the radio settings retry takes more than
/// the sum of both: `heltec_v4_sensor` 457,792 bytes keyed.
/// Raised from 448 to 450 KiB for the fixes of the 1.19.0.1 review, all of them merged:
/// `heltec_v4_sensor` 460,384 bytes keyed against 456,336 in CI before them (+4,048).
/// Raised from 450 to 460 KiB for the radio health check: `heltec_v4_sensor` 467,632 bytes keyed
/// against 459,376 in CI before it (+8,256), and up to 470,192 with the other fixes of the 1.19.0.1
/// review.
/// Raised from 460 to 462 KiB for ZephCore 1.19.2's radio changes (recalibration on temperature
/// drift, the paused backoff, one resend): `heltec_v4_sensor` 471,840 bytes keyed against 469,088
/// before (+2,752). A release build can be 400 bytes larger.
/// Raised from 462 to 467 KiB for low-battery mode (`lowbatt` and `eco`, the shared deep-sleep
/// code): `heltec_v4_sensor` 476,896 bytes keyed against 471,840 before (+5,056). A release build
/// can be 400 bytes larger.
const HELTEC_V4_TARGET: u32 = 467;
/// Warn target (KiB) of the Heltec V3 observer (as [`ESP_OBSERVER_TARGET`]). Measured 1,027,424
/// bytes (1003.3 KiB).
/// Raised from 1004 to 1005 KiB for the retained clock marking a GPS time not vouched for across a warm reset: 1,028,224 bytes keyed
/// against 1,028,016 before (+208).
/// Raised from 1,005 to 1,007 KiB for the radio preset checks (each radio's own frequency range,
/// transmit kept off after a refused preset): `heltec_v3_observer` 1,030,784 bytes keyed
/// against 1,029,056.
/// Raised from 1007 to 1010 KiB, the raises for ZephCore 1.19.1's listen-before-talk rework and
/// the limits on forwards added up: `heltec_v3_observer` 1,032,960 bytes keyed
/// against 1,030,352.
/// Raised from 1,010 to 1,017 KiB for the radio health check: `heltec_v3_observer` 1,040,624 bytes
/// keyed against 1,032,656 in CI before it (+7,968), and up to 1,040,624 with the other fixes of
/// the 1.19.0.1 review.
/// Raised from 1,017 to 1,018 KiB for ZephCore 1.19.2's request filter (sweepers, the seven-day
/// rule, the new table file): `heltec_v3_observer` 1,041,168 bytes keyed against 1,040,960 before
/// (+208). A release build can be 400 bytes larger.
/// Raised from 1,018 to 1,019 KiB for ZephCore 1.19.2's radio changes (recalibration on temperature
/// drift, the paused backoff, one resend): `heltec_v3_observer` 1,043,008 bytes keyed against
/// 1,041,168 before (+1,840). A release build can be 400 bytes larger.
/// Raised from 1,019 to 1,020 KiB for low-battery mode (`lowbatt` and `eco`, the shared deep-sleep
/// code): `heltec_v3_observer` 1,043,952 bytes keyed against 1,043,008 before (+944). A release
/// build can be 400 bytes larger.
const HELTEC_V3_OBSERVER_TARGET: u32 = 1020;
/// Warn target (KiB) of the Heltec V4 and V4-R8 observers (as [`ESP_OBSERVER_TARGET`]). Measured
/// 1,025,248 bytes (V4, 1001.2 KiB, which sets it) and 1,024,752 bytes (V4-R8).
/// Raised from 1002 to 1003 KiB for the mesh time sync's admission cap and vouch cutoff: the V4
/// observer 1,026,256 bytes keyed against 1,025,968 (+288).
/// Raised from 1,003 to 1,005 KiB for the radio preset checks (each radio's own frequency range,
/// transmit kept off after a refused preset): `heltec_v4_observer` 1,028,176 bytes keyed
/// against 1,026,576.
/// Raised from 1005 to 1007 KiB, the raises for ZephCore 1.19.1's listen-before-talk rework and
/// the limits on forwards added up: `heltec_v4_observer` 1,030,400 bytes keyed
/// against 1,027,696.
/// Raised from 1,007 to 1,015 KiB for the radio health check: `heltec_v4_observer` 1,038,080 bytes
/// keyed against 1,030,112 in CI before it (+7,968), and up to 1,038,080 with the other fixes of
/// the 1.19.0.1 review.
/// Raised from 1,015 to 1,017 KiB for ZephCore 1.19.2's radio changes (recalibration on temperature
/// drift, the paused backoff, one resend): `heltec_v4_observer` 1,040,320 bytes keyed against
/// 1,038,384 before (+1,936). A release build can be 400 bytes larger.
/// Raised from 1,017 to 1,018 KiB for low-battery mode (`lowbatt` and `eco`, the shared deep-sleep
/// code): `heltec_v4_observer` 1,041,168 bytes keyed against 1,040,320 before (+848). A release
/// build can be 400 bytes larger.
const HELTEC_V4_OBSERVER_TARGET: u32 = 1018;
/// History of the plain OTA target (`ESP_OTA_TARGET`, 857 KiB at the end; no image has it now that
/// every ESP32-S3 repeater and room server that has the OTA hotspot also sleeps, so
/// [`ESP_OTA_SLEEP_TARGET`] below is that target plus 5 KiB):
/// the ESP32-S3 repeater and room server (no uplink): 825 to 827 KiB with
/// WiFi OTA (the target dates from 866 to 868 KiB). The WiFi driver blobs and the TCP/IP stack add
/// about 380 KiB, the OTA slot writer, the package and image-key checks and the hotspot's session
/// key about 18 KiB. ZephCore's XIAO ESP32-S3 repeater with WiFi OTA is about 778 KiB. Lowered
/// from 872 to 838 KiB with opt-level "z" for most crates: measured 830 to 834 KiB, from 841 to
/// 843 KiB. Lowered from 838 to 830 KiB with the WARN log level (`warn-logs`): measured 823 to
/// 826 KiB. Raised from 830 to 838 KiB for MeshCore 1.19: the server work (the read-only
/// password and shared logins, the repeater's telemetry subscriptions and pushes, GPS movement
/// alerts, the UTF-8 text rule) and the gps and companion CLI forms (`gps once|firstfix|fix_stats`,
/// after outlining took 1.5 KiB back). Measured: the repeater 837.0 KiB (857,056 bytes on the
/// RAK3112, 856,944 on the XIAO, from 847,344), the room server 829.7 KiB. Raised from 838 to
/// 841 KiB for the read-only replay marks that survive guest churn and reboots (the 40-key
/// ring and the `acl_sh` sidecar): measured 839.7 KiB (859,872 bytes on the RAK3112, from about
/// 857,600). Raised from 841 to 843 KiB for
/// the SX1262 0x08B5 receive fix (+0.6 KiB) measured with an OTA key built in, as CI and the
/// release measure: the RAK3112 repeater 841.6 KiB (861,824 bytes). Raised from 843 to 853 KiB for
/// ZephCore 1.19.1's dead-pair filter (the table and its rules, the `filter` commands and the
/// streamed `/repeater/filter` write; about 9.6 KiB on the xtensa code, 2 KiB of it the write):
/// the XIAO ESP32-S3 repeater measured 872,016 bytes against 862,576 before. Measured keyed (`EM_OTA_PUBKEY` set), as CI and the release build.
/// ZephCore's filter is the same 2 KiB table and rules in 428 lines of C++ (`FwdFilter.cpp`); its
/// image delta was not measured. The Rust port costs about 9 KiB of code: the list commands
/// with their `core::fmt` use, the streamed atomic write (the largest piece, about 2 KiB on
/// xtensa) and the load checks.
/// Raised from 853 to 854 KiB for ZephCore 1.18.3's clock slew (the slewing wall clock with its
/// 64-bit arithmetic, the anchor guard that keeps what the uplink signs from going back, and the
/// `time`/`clock sync` replies; 0.8 KiB on the xtensa code): the XIAO ESP32-S3 repeater measured
/// 873,968 bytes against 873,168 before, keyed (`EM_OTA_PUBKEY` set).
/// Raised again from 854 to 855 KiB for the retained slew lead that survives a panic or halt
/// (`LAST_LEAD` and its re-binding in `store_estimate`): measured keyed, 874,560 bytes (64 over 854 KiB).
/// Raised again from 855 to 856 KiB for ZephCore 1.19.1's twin guard (the 16-entry table of 32 bytes, its CRC-32, the receive and forward hooks and `get/set
/// twin.guard`; about 2 KiB on xtensa): measured keyed, the RAK3112 repeater 876,384 bytes (855.8 KiB), 1,824 over the slew-only 874,560. ZephCore's twin guard is the same table and rules in 101 lines of C++
/// (`TwinGuard.cpp`); its image delta was not measured.
/// Raised again from 856 to 857 KiB for the OTA start hardening (the hotspot key wiped on drop, so
/// the OTA replies carry drop code, and the start origin passed to the board): measured with the
/// CI stand-in key, the XIAO ESP32-S3 repeater 876,704 bytes against 876,448 before.
/// Warn target (KiB) of the XIAO ESP32-S3 and RAK3112 repeater and room server, which have automatic light sleep
/// (feature `light-sleep`: the esp-rtos idle hook with esp-hal's sleep code, the wake policy, the
/// USB probe, the sleep meter and `get pm`, the button task): the plain OTA target plus 5 KiB. The
/// first builds measured +5.4 KB: the repeater 846.9 KiB (867,248 bytes) with the CI stand-in
/// key, when the plain OTA target was 843 KiB. The XIAO ESP32-S3 images measure the same: with the
/// feature they grew by 5,120 (repeater) and 5,152 bytes (room server), measured keyed
/// (`EM_OTA_PUBKEY` set), to 882,272 and 862,736 bytes (861.6 and 842.5 KiB), so the one target
/// serves both boards.
/// Raised from 861 to 862 KiB with the plain OTA target for the OTA start hardening: measured with
/// the CI stand-in key, the RAK3112 repeater 881,840 bytes against 881,600 before.
/// Raised from 862 to 863 KiB for the T-Beam 1W's shared part: the `zc.fan*` keys of `prefs.json`
/// (read, checked and kept on every board, so the file means the same to every image) and the
/// radio's transmit-start signal for the fan task (the fan code itself is behind `pa-fan`):
/// measured with the CI stand-in key, the RAK3112 repeater 882,832 bytes against 882,512 before,
/// the XIAO's 882,752 against 882,480.
/// Raised from 863 to 864 KiB for the mesh time sync's admission cap and the vouch cutoff (senders
/// heard after a GPS time do not vouch for it): the XIAO ESP32-S3 repeater 883,824 bytes keyed
/// against 883,504 (+320), the RAK3112's 883,888 against 883,584.
/// Raised from 864 to 866 KiB for the radio preset checks (each radio's own frequency range,
/// transmit kept off after a refused preset): `rak3112_repeater` 886,480 bytes keyed
/// against 884,240.
/// Raised from 866 to 870 KiB, the raises for ZephCore 1.19.1's listen-before-talk rework and
/// the limits on forwards added up: `rak3112_repeater` 891,120 bytes keyed
/// against 886,464.
/// Raised from 870 to 871 KiB because the merge with the radio settings retry takes more than
/// the sum of both: `rak3112_repeater` 891,120 bytes keyed.
/// Raised from 871 to 874 KiB for the fixes of the 1.19.0.1 review, all of them merged:
/// `rak3112_repeater` 894,240 bytes keyed against 890,352 in CI before them (+3,888).
/// Raised from 874 to 883 KiB for the radio health check: `rak3112_repeater` 901,168 bytes keyed
/// against 893,056 in CI before it (+8,112), and up to 903,712 with the other fixes of the 1.19.0.1
/// review.
/// Raised from 883 to 885 KiB for ZephCore 1.19.2's request filter (sweepers, the seven-day rule,
/// the new table file): `rak3112_repeater` 905,296 bytes keyed against 903,232 before (+2,064). A
/// release build can be 400 bytes larger.
/// Raised from 885 to 888 KiB for ZephCore 1.19.2's radio changes (recalibration on temperature
/// drift, the paused backoff, one resend): `rak3112_repeater` 908,192 bytes keyed against 905,296
/// before (+2,896). A release build can be 400 bytes larger.
/// Raised from 888 to 890 KiB for low-battery mode (`lowbatt` and `eco`, the shared deep-sleep
/// code): `rak3112_repeater` 910,800 bytes keyed against 908,192 before (+2,608). A release build
/// can be 400 bytes larger.
const ESP_OTA_SLEEP_TARGET: u32 = 890;
/// Warn target (KiB) of the ESP32-S3 `*-uplink` repeater and room server: 1355 to 1356 KiB with
/// the broker uplink (feature `wifi`, which includes WiFi OTA), up from 866 to 868 KiB with WiFi
/// OTA alone. The WiFi station with DHCP and DNS, MbedTLS, the MQTT and WebSocket clients, the
/// uplink add-on and its CLI, the network thread and the PSRAM heap add about 490 KiB. The
/// add-on's blank is all zero, so the role static stays in `.bss` (it was in `.data`, about
/// 33 KiB of flash, when the target was 1386 KiB). The uplink is off until `uplink.enable on`.
/// Raised from 1360 to 1376 KiB with the console fixes (masked secrets, the CA paste's line ends,
/// abort and certificate-only check, `mqtt0.enable`): measured 1358 to 1359 KiB, which left under
/// 1 KiB for review fixes. Lowered from 1376 to 1133 KiB with the from-C MbedTLS profile
/// (`tls-min`, 245 KiB smaller than the prebuilt `tls`): measured 1126 to 1129 KiB. Lowered from
/// 1133 to 1112 KiB with opt-level "z" for most crates: measured 1106 to 1109 KiB. Lowered from
/// 1112 to 1094 KiB without the OTA hotspot (the images update over their station): measured 1087
/// to 1090 KiB. Lowered from 1094 to 1085 KiB with the WARN log level (`warn-logs`): measured
/// 1078 to 1081 KiB. Raised from 1085 to 1096 KiB for SHA-1 and RSA-PSS certificates in MbedTLS
/// (`alg-sha1`, `alg-rsa-pss`; without them a broker chain signed with either does not even parse,
/// in either TLS mode): measured 1090 to 1093 KiB. Raised from 1096 to 1105 KiB for MeshCore
/// 1.19's server work and gps and companion CLI forms (as the plain repeater): the repeater
/// measured 1103.4 KiB (1,129,872 bytes, from 1,119,264). Raised from 1105 to 1108 KiB because
/// the release build, with `EM_OTA_PUBKEY` built in, is about 0.6 KiB larger than the dev build
/// that local and CI builds measure: the repeater uplink was 1,131,296 bytes as a dev build and
/// 1,131,936 bytes (1105.4 KiB) in the release job, which failed the gate. Raised from 1108 to
/// 1118 KiB for ZephCore 1.19.1's dead-pair filter, as the plain repeater: the XIAO repeater
/// uplink 1,142,816 bytes against 1,134,016 before. Measured keyed (`EM_OTA_PUBKEY` set); the cost is the plain
/// repeater's, compared with ZephCore there.
/// Raised by 1 KiB for ZephCore 1.18.3's clock slew (the slewing wall clock, the retained slew lead and the time-source rules, about 0.6 KiB): measured keyed (`EM_OTA_PUBKEY` set), the XIAO repeater uplink 1,145,344 bytes against 1,143,888 before.
/// Raised from 1121 to 1122 KiB for the board layer for the Heltec boards (PSRAM, wired-link and battery fields, the RNG's ADC1 lend path now compiled on every board): measured with the CI stand-in key,
/// the XIAO ESP32-S3 repeater-uplink 1,148,304 bytes against 1,147,696 before, the RAK3112's 1,148,464 against 1,147,744.
/// Raised from 1122 to 1123 KiB for the T-Beam 1W's shared part (the `zc.fan*` prefs keys and the
/// transmit-start signal, as [`ESP_OTA_SLEEP_TARGET`]): measured with the CI stand-in key, the
/// RAK3112 repeater-uplink 1,149,232 bytes against 1,148,848 before, the XIAO's 1,149,056 against
/// 1,148,704.
/// Raised from 1123 to 1124 KiB for the mesh time sync's admission cap and vouch cutoff: the XIAO
/// ESP32-S3 uplink repeater 1,150,000 bytes keyed against 1,149,648 (+352), the RAK3112's
/// 1,150,176 against 1,149,840.
/// Raised from 1,124 to 1,127 KiB for the radio preset checks (each radio's own frequency range,
/// transmit kept off after a refused preset): `rak3112_repeater_uplink` 1,153,168 bytes keyed
/// against 1,150,704.
/// Raised from 1127 to 1131 KiB, the raises for ZephCore 1.19.1's listen-before-talk rework and
/// the limits on forwards added up: `rak3112_repeater_uplink` 1,157,376 bytes keyed
/// against 1,152,768.
/// Raised from 1,131 to 1,135 KiB for the fixes of the 1.19.0.1 review, all of them merged:
/// `rak3112_repeater_uplink` 1,161,120 bytes keyed against 1,156,608 in CI before them (+4,512).
/// Raised from 1,135 to 1,144 KiB for the radio health check: `rak3112_repeater_uplink` 1,168,352
/// bytes keyed against 1,160,000 in CI before it (+8,352), and up to 1,170,784 with the other fixes
/// of the 1.19.0.1 review.
/// Raised from 1,144 to 1,146 KiB for ZephCore 1.19.2's request filter (sweepers, the seven-day
/// rule, the new table file): `rak3112_repeater_uplink` 1,172,592 bytes keyed against 1,170,464
/// before (+2,128). A release build can be 400 bytes larger.
/// Raised from 1,146 to 1,149 KiB for ZephCore 1.19.2's radio changes (recalibration on temperature
/// drift, the paused backoff, one resend): `rak3112_repeater_uplink` 1,175,440 bytes keyed against
/// 1,172,592 before (+2,848). A release build can be 400 bytes larger.
/// Raised from 1,149 to 1,151 KiB for low-battery mode (`lowbatt` and `eco`, the shared deep-sleep
/// code): `rak3112_repeater_uplink` 1,178,208 bytes keyed against 1,175,440 before (+2,768). A
/// release build can be 400 bytes larger.
const ESP_UPLINK_TARGET: u32 = 1151;
/// Raised again from 1119 to 1121 KiB for ZephCore 1.19.1's twin guard, as the plain repeater (about 1.9 KiB): the RAK3112 repeater uplink 1,147,232 bytes (1120.3 KiB) keyed.
/// Warn target (KiB) of the ESP32-S3 sensor and KISS modem (no WiFi): 291 to 414 KiB, the OTA
/// boot check and confirmation (linked into every image) included. Lowered from 436 to 418 KiB
/// with opt-level "z" for most crates (the sensor was 421 KiB). The KISS modem builds with the
/// WARN log level (288 KiB); the sensor keeps INFO (413 KiB), which this target is set by.
/// Raised from 418 to 424 KiB for MeshCore 1.19: the sensor logins (guest and read-only, the
/// location rules), GPS movement alerts, the gps and companion CLI forms and the sensor's `io`
/// writes. The sensor measured 422.9 KiB (433,056 bytes, from 425,232). Raised from 424 to
/// 427 KiB for the read-only replay marks that survive guest churn and reboots (the 40-key
/// ring and the `acl_sh` sidecar): measured 426.1 KiB (436,336 bytes, from 433,488). Raised from 427 to 428 KiB for
/// the SX1262 0x08B5 receive fix (+0.6 KiB) measured with an OTA key built in, as CI and the
/// release measure: the RAK3112 sensor 427.2 KiB (437,440 bytes).
/// Raised from 428 to 429 KiB for the FEM receive-gain plumbing (`radio.fem.rxgain`: the radio
/// request, the role CLI and KISS paths, compiled into every SX126x image): measured with the
/// CI stand-in key, the RAK3112 sensor 428.1 KiB (438,416 bytes).
/// Raised by 1 KiB for ZephCore 1.18.3's clock slew (the slewing wall clock, the retained slew lead and the time-source rules, about 0.6 KiB): measured keyed (`EM_OTA_PUBKEY` set), the XIAO sensor 439,808 bytes against 439,168 before.
/// Raised from 430 to 431 KiB for the board layer for the Heltec boards (PSRAM, wired-link and battery fields, the RNG's ADC1 lend path now compiled on every board): measured with the CI stand-in key,
/// the XIAO ESP32-S3 sensor 440,576 bytes against 440,304 before.
const ESP_TARGET: u32 = 431;
/// Warn target (KiB) of the XIAO ESP32-S3 and RAK3112 sensor, which have automatic light sleep (see
/// [`ESP_OTA_SLEEP_TARGET`]): [`ESP_TARGET`] plus 5 KiB. The first build measured +4.9 KB, 432.9 KiB
/// (443,312 bytes) with the CI stand-in key, when [`ESP_TARGET`] was 429 KiB. Separate from [`ESP_TARGET`], so the KISS modem's
/// gate is not loosened. The XIAO sensor measured +5,136 bytes with the feature, keyed
/// (`EM_OTA_PUBKEY` set): 445,744 bytes (435.3 KiB).
/// Raised from 435 to 436 KiB for the OTA start hardening (as the plain OTA target): measured with
/// the CI stand-in key, the RAK3112 sensor 445,696 bytes against 445,440 before.
/// Raised from 436 to 437 KiB for the T-Beam 1W's shared part (the `zc.fan*` prefs keys and the
/// transmit-start signal, as [`ESP_OTA_SLEEP_TARGET`]): measured with the CI stand-in key, the
/// RAK3112 sensor 446,640 bytes against 446,304 before.
/// Raised from 437 to 438 KiB for the mesh time sync's admission cap and vouch cutoff: the RAK3112
/// sensor 447,728 bytes keyed against 447,360 (+368), the XIAO ESP32-S3's 447,472 against 447,104.
/// Raised from 438 to 440 KiB for the radio preset checks (each radio's own frequency range,
/// transmit kept off after a refused preset): `rak3112_sensor` 450,016 bytes keyed
/// against 448,112.
/// Raised from 440 to 444 KiB, the raises for ZephCore 1.19.1's listen-before-talk rework and
/// the limits on forwards added up: `rak3112_sensor` 454,448 bytes keyed
/// against 449,520.
/// Raised from 444 to 447 KiB for the fixes of the 1.19.0.1 review, all of them merged:
/// `rak3112_sensor` 457,216 bytes keyed against 453,088 in CI before them (+4,128).
/// Raised from 447 to 457 KiB for the radio health check: `rak3112_sensor` 464,560 bytes keyed
/// against 456,224 in CI before it (+8,336), and up to 467,152 with the other fixes of the 1.19.0.1
/// review.
/// Raised from 457 to 459 KiB for ZephCore 1.19.2's radio changes (recalibration on temperature
/// drift, the paused backoff, one resend): `rak3112_sensor` 468,816 bytes keyed against 466,000
/// before (+2,816). A release build can be 400 bytes larger.
/// Raised from 459 to 461 KiB for low-battery mode (`lowbatt` and `eco`, the shared deep-sleep
/// code): `rak3112_sensor` 471,296 bytes keyed against 468,816 before (+2,480). A release build can
/// be 400 bytes larger.
const ESP_SENSOR_SLEEP_TARGET: u32 = 461;
/// Warn target (KiB) of the ESP32-S3 observers: 1004 KiB (XIAO and RAK3112; they were 1266 KiB
/// before the from-C MbedTLS profile, `tls-min`, and the removal of the OTA hotspot, which the
/// observer does not use: its upload page runs on its station). Up from 1241 KiB at that time with
/// several brokers (one session per slot on a network thread of its own, the PSRAM heap), the
/// WebSocket client and the signed auth tokens; the role static is all zero and in `.bss`. The WiFi
/// driver blobs, the TCP/IP stack and MbedTLS dominate them. ZephCore ships no XIAO ESP32-S3
/// observer. Lowered from 1008 to 994 KiB with opt-level "z" for most crates: measured 990 KiB.
/// Lowered from 994 to 986 KiB with the WARN log level (`warn-logs`): measured 982 KiB. Raised
/// from 986 to 997 KiB for SHA-1 and RSA-PSS certificates in MbedTLS (as the uplink images):
/// measured 993 KiB.
/// Raised from 997 to 998 KiB for the radio preset checks (each radio's own frequency range,
/// transmit kept off after a refused preset): `rak3112_observer` 1,021,184 bytes keyed
/// against 1,019,552.
/// Raised from 998 to 999 KiB, the raises for ZephCore 1.19.1's listen-before-talk rework and
/// the limits on forwards added up: `rak3112_observer` 1,023,600 bytes keyed
/// against 1,020,992.
/// Raised from 999 to 1000 KiB because the merge with the radio settings retry takes more than
/// the sum of both: `rak3112_observer` 1,023,600 bytes keyed.
/// Raised from 1,000 to 1,001 KiB for the fixes of the 1.19.0.1 review, all of them merged:
/// `rak3112_observer` 1,023,936 bytes keyed against 1,023,232 in CI before them (+704).
/// Raised from 1,001 to 1,008 KiB for the radio health check: `rak3112_observer` 1,031,312 bytes
/// keyed against 1,023,264 in CI before it (+8,048), and up to 1,031,312 with the other fixes of
/// the 1.19.0.1 review.
/// Raised from 1,008 to 1,010 KiB for ZephCore 1.19.2's radio changes (recalibration on temperature
/// drift, the paused backoff, one resend): `rak3112_observer` 1,033,264 bytes keyed against
/// 1,031,360 before (+1,904). A release build can be 400 bytes larger.
const ESP_OBSERVER_TARGET: u32 = 1010;
/// Whether the observer images go into the release assets. They passed the hardware tests and a
/// 24 h soak (the XIAO one; the RAK3112 observer is released with it, marked untested).
const OBSERVER_RELEASED: bool = true;
/// Whether the `*-uplink` repeater and room-server images go into the release assets. They passed
/// the hardware tests and a 24 h soak (the XIAO ones; the RAK3112's are released with them, marked untested).
const UPLINK_RELEASED: bool = true;
/// Whether the `repeater-bridge-rs232` and `repeater-bridge-espnow` images go into the release
/// assets. They passed the hardware tests (two bridged repeaters, interop with stock upstream
/// MeshCore bridge nodes) and a soak (the XIAO nRF52840, RAK3401 and XIAO ESP32-S3 ones; the
/// RAK3112 ones are released with them, marked untested).
const BRIDGE_RELEASED: bool = true;
/// Warn target (KiB) of the ESP32-S3 `repeater-bridge-rs232` images: 850 KiB. The first builds
/// measured 853 KiB (874,080 to 874,096 bytes), 20 KiB above the plain repeater's 834 KiB: the
/// async UART1 driver and transport task (about 8 KiB), the bridge logic, its CLI and the
/// `bridge` object of `prefs.json`; the target was then the plain repeater's 872 KiB. Lowered to
/// 850 KiB with opt-level "z" for most crates and the WARN log level: measured 846 KiB (862 KiB
/// before), 19 KiB above the plain repeater. Raised from 850 to 858 KiB for MeshCore 1.19's
/// server work and gps and companion CLI forms (as the plain repeater): measured 856.4 KiB
/// (876,992 bytes). Raised from 858 to 861 KiB for the read-only replay marks that survive guest
/// churn and reboots, as the plain repeater: measured 859.2 KiB (879,792 bytes). Raised from 861 to 863 KiB for
/// the SX1262 0x08B5 receive fix (+0.6 KiB) measured with an OTA key built in, as CI and the
/// release measure: the RAK3112 RS232 bridge 860.9 KiB (881,568 bytes). Raised from 863 to
/// 873 KiB for ZephCore 1.19.1's dead-pair filter, as the plain repeater: the RAK3112 bridge
/// 891,600 bytes (870.7 KiB). Measured keyed (`EM_OTA_PUBKEY` set); the cost is the plain
/// repeater's, compared with ZephCore there.
/// Raised by 1 KiB for ZephCore 1.18.3's clock slew (the slewing wall clock, the retained slew lead and the time-source rules, about 0.6 KiB): measured keyed (`EM_OTA_PUBKEY` set), the RAK3112 RS232 bridge 893,968 bytes.
/// Raised again from 874 to 875 KiB for ZephCore 1.19.1's twin guard, as the plain repeater (about 1.9 KiB): the RAK3112 RS232 bridge 895,920 bytes (874.9 KiB) keyed.
/// Raised from 875 to 876 KiB for ZephCore 1.19.1's `prefs.json` (`fwd_filter` always written, the
/// Radiacode `rad`/`rad_int` settings kept and saved): the RAK3112 RS232 bridge 896,240 bytes keyed.
/// Raised from 876 to 877 KiB for the board layer for the Heltec boards (PSRAM, wired-link and battery fields, the RNG's ADC1 lend path now compiled on every board): measured with the CI stand-in key,
/// the RAK3112 repeater-bridge-rs232 897,136 bytes against 896,672 before.
/// Raised from 877 to 878 KiB for the retained clock marking a GPS time not vouched for across a warm reset: the RAK3112
/// repeater-bridge-rs232 898,128 bytes keyed against 897,920 before (+208).
/// Raised from 878 to 879 KiB for keeping a held advert until it is queued and ending the advert
/// hold only on a mesh step the clock took: the RAK3112 repeater-bridge-rs232 899,072 bytes keyed
/// (at 878 KiB exactly; local keyed builds come out about 100 bytes under CI's).
/// Raised from 879 to 881 KiB for the radio preset checks (each radio's own frequency range,
/// transmit kept off after a refused preset): `rak3112_repeater_bridge_rs232` 901,456 bytes keyed
/// against 899,184.
/// Raised from 881 to 884 KiB, the raises for ZephCore 1.19.1's listen-before-talk rework and
/// the limits on forwards added up: `rak3112_repeater_bridge_rs232` 906,016 bytes keyed
/// against 901,472.
/// Raised from 884 to 885 KiB because the merge with the radio settings retry takes more than
/// the sum of both: `rak3112_repeater_bridge_rs232` 906,016 bytes keyed.
/// Raised from 885 to 889 KiB for the fixes of the 1.19.0.1 review, all of them merged:
/// `rak3112_repeater_bridge_rs232` 909,104 bytes keyed against 905,136 in CI before them (+3,968).
/// Raised from 889 to 898 KiB for the radio health check: `rak3112_repeater_bridge_rs232` 915,920
/// bytes keyed against 907,952 in CI before it (+7,968), and up to 918,464 with the other fixes of
/// the 1.19.0.1 review.
/// Raised from 898 to 899 KiB for ZephCore 1.19.2's request filter (sweepers, the seven-day rule,
/// the new table file): `rak3112_repeater_bridge_rs232` 919,792 bytes keyed against 917,904 before
/// (+1,888). A release build can be 400 bytes larger.
/// Raised from 899 to 902 KiB for ZephCore 1.19.2's radio changes (recalibration on temperature
/// drift, the paused backoff, one resend): `rak3112_repeater_bridge_rs232` 922,704 bytes keyed
/// against 919,792 before (+2,912). A release build can be 400 bytes larger.
/// Raised from 902 to 904 KiB for low-battery mode (`lowbatt` and `eco`, the shared deep-sleep
/// code): `rak3112_repeater_bridge_rs232` 925,264 bytes keyed against 922,704 before (+2,560). A
/// release build can be 400 bytes larger.
const ESP_BRIDGE_RS232_TARGET: u32 = 904;
/// Warn target (KiB) of the ESP32-S3 `repeater-bridge-espnow` images: 880 KiB. The first builds
/// measured 860 KiB (880,832 to 881,008 bytes), 27 KiB above the plain repeater: the WiFi
/// station start without an access point, the ESP-NOW driver and task, the bridge logic, its CLI
/// and the `bridge` object of `prefs.json`. The WiFi driver blobs are already in the plain
/// repeater for its OTA hotspot. Lowered from 880 to 855 KiB with opt-level "z" for most crates
/// and the WARN log level: measured 851 KiB (870 KiB before), 24 KiB above the plain repeater.
/// Raised from 855 to 863 KiB for MeshCore 1.19's server work and gps and companion CLI forms
/// (as the plain repeater): measured 861.5 KiB (882,176 bytes). Raised from 863 to 866 KiB for
/// the read-only replay marks that survive guest churn and reboots, as the plain repeater:
/// measured 864.3 KiB (885,088 bytes). Raised from 866 to 868 KiB for
/// the SX1262 0x08B5 receive fix (+0.6 KiB) measured with an OTA key built in, as CI and the
/// release measure: the RAK3112 ESP-NOW bridge 866.2 KiB (886,976 bytes). Raised from 868 to
/// 878 KiB for ZephCore 1.19.1's dead-pair filter, as the plain repeater: the RAK3112 bridge
/// 897,072 bytes (876.0 KiB). Measured keyed (`EM_OTA_PUBKEY` set); the cost is the plain
/// repeater's, compared with ZephCore there.
/// Raised by 1 KiB for ZephCore 1.18.3's clock slew (the slewing wall clock, the retained slew lead and the time-source rules, about 0.6 KiB): measured keyed (`EM_OTA_PUBKEY` set), the RAK3112 ESP-NOW bridge 899,408 bytes.
/// Raised by 1 KiB for the unmountable-storage boot warning (about 0.2 KiB): the RAK3112 ESP-NOW
/// bridge 902,272 bytes keyed.
/// Raised by 1 KiB for the retained clock keeping a restored GPS time unvouched through boot (the mark recorded before the clock is set, and the sink told each set's source): the RAK3112 ESP-NOW bridge 903,328 bytes keyed against 903,120
/// before (+208).
/// Raised from 883 to 884 KiB for keeping a held advert until it is queued and ending the advert
/// hold only on a mesh step the clock took: the RAK3112 ESP-NOW bridge 904,112 bytes keyed (80
/// bytes under 883 KiB, less than local keyed builds come out under CI's).
/// Raised from 884 to 886 KiB for the radio preset checks (each radio's own frequency range,
/// transmit kept off after a refused preset): `rak3112_repeater_bridge_espnow` 906,544 bytes keyed
/// against 904,224.
/// Raised from 886 to 889 KiB, the raises for ZephCore 1.19.1's listen-before-talk rework and
/// the limits on forwards added up: `rak3112_repeater_bridge_espnow` 911,056 bytes keyed
/// against 906,608.
/// Raised from 889 to 890 KiB because the merge with the radio settings retry takes more than
/// the sum of both: `rak3112_repeater_bridge_espnow` 911,056 bytes keyed.
/// Raised from 890 to 893 KiB for the fixes of the 1.19.0.1 review, all of them merged:
/// `rak3112_repeater_bridge_espnow` 913,888 bytes keyed against 910,000 in CI before them (+3,888).
/// Raised from 893 to 903 KiB for the radio health check: `rak3112_repeater_bridge_espnow` 920,912
/// bytes keyed against 912,720 in CI before it (+8,192), and up to 923,344 with the other fixes of
/// the 1.19.0.1 review.
/// Raised from 903 to 904 KiB for ZephCore 1.19.2's request filter (sweepers, the seven-day rule,
/// the new table file): `rak3112_repeater_bridge_espnow` 924,848 bytes keyed against 922,976 before
/// (+1,872). A release build can be 400 bytes larger.
/// Raised from 904 to 907 KiB for ZephCore 1.19.2's radio changes (recalibration on temperature
/// drift, the paused backoff, one resend): `rak3112_repeater_bridge_espnow` 927,856 bytes keyed
/// against 924,848 before (+3,008). A release build can be 400 bytes larger.
/// Raised from 907 to 909 KiB for low-battery mode (`lowbatt` and `eco`, the shared deep-sleep
/// code): `rak3112_repeater_bridge_espnow` 930,384 bytes keyed against 927,856 before (+2,528). A
/// release build can be 400 bytes larger.
const ESP_BRIDGE_ESPNOW_TARGET: u32 = 909;
/// Raised again from 879 to 881 KiB for ZephCore 1.19.1's twin guard, as the plain repeater (about 1.9 KiB): the RAK3112 ESP-NOW bridge 901,200 bytes (880.1 KiB) keyed.
/// Warn target (KiB) of the T-Deck companion (feature `tdeck-ui`, no OTA hotspot, no WiFi): the
/// first build measured 863.6 KiB (884,352 bytes): the companion without the WiFi driver blobs
/// (about 380 KiB less than the XIAO companion), plus the PSRAM heap, the shared SPI bus, the
/// ST7789 driver with its boot test picture, and the keyboard and trackball. Raised from 866 to
/// 1058 KiB for the on-device UI: em-ui (screens, widgets, text layout and its font tables) and
/// em-app's UI bridge with the companion's UI tap: measured 1054.4 KiB (1,079,680 bytes), about
/// 191 KiB more. Raised from 1058 to 1236 KiB for the microSD card store: the SD-over-SPI driver,
/// embedded-sdmmc, the encrypted journal, snapshots, manifests and recovery (em-sdstore, about
/// 60 KiB), the storage task with its backup and rollback-counter logic (about 32 KiB), the age
/// writer with scrypt, XChaCha20-Poly1305, HKDF and HMAC (about 11 KiB), the 2048-word passphrase
/// list, and the bridge's journal, snapshot and contact-overflow side: measured 1231.6 KiB
/// (1,261,184 bytes), about 174 KiB more. Raised from 1236 to 1268 KiB for the COARSE UI (the
/// tile home with its traffic strip and quick reply, the six sections, the Settings pages, the
/// Radio packet log and the boot splash with its logo bitmaps) and the bridge's 64-packet log,
/// the companion's packet tap and the card's message recount: measured 1266.0 KiB (1,296,368
/// bytes), about 34 KiB more. Raised from 1268 to 1280 KiB for the storage review fixes: the
/// hardened FAT code (range-checked clusters and bounded chain walks in the vendored
/// embedded-sdmmc, the geometry checks), the stepped history and snapshot reads, the backup export
/// that skips damaged data with `damaged` lines, the final snapshot at a halt and the rebuilt-card
/// hold: measured 1274.8 KiB (1,305,392 bytes, with the em-ui work of the same day), about 9 KiB
/// more. Raised from 1280 to 1320 KiB (the measured size rounded up to the next 8 KiB) for the
/// battery reading (ADC1 lent by the entropy source), the polish (the settings editors with their
/// preset list, chat day dividers, the panel's sleep on screen timeout) and the GPS (em-app's duty
/// cycle and NMEA reader, the UART1 port with its speed probe and module query, the Device page's
/// GPS rows, the telemetry location): measured 1318.1 KiB (1,349,744 bytes), about 43 KiB more.
/// Raised from 1320 to 1336 KiB after the review fixes of that work (the GPS log allow-list and
/// probe memory, the settings wait, the name editor's note, the 64-bit storage timers): measured
/// 1319.3 KiB (1,350,960 bytes), so 1320 left under 1 KiB. The T-Deck image is development only
/// and still growing (GPS, then the apps), and a target within a KiB of the image warns on every
/// small change; 1336 KiB is the measured size plus 16 KiB, rounded up to the next 8 KiB.
/// Raised from 1336 to 1408 KiB for the full on-screen settings: the generic settings API
/// (em-ui's setting descriptors and checks, the bridge's copy of every setting), the node's
/// setters (each CLI-backed setting run as its CLI line, the app-only ones checked and written
/// directly), the editors and pages of the COARSE UI's Settings (numbers, enums, bits, text, PIN,
/// lists, custom radio, the danger zone) and the backlight's pulse dimmer: measured 1390.5 KiB
/// (1,423,824 bytes), about 71 KiB more; 1408 KiB is that plus 16 KiB, rounded up to the next
/// 8 KiB.
/// Raised from 1408 to 1848 KiB for the handheld's on-demand WiFi and OTA groundwork
/// (`handheld-ota`): the WiFi driver blobs with coexistence, the TCP/IP stack with DHCP, the OTA
/// hotspot with its DHCP server and upload page, the slot writer, the WiFi manager and its
/// network thread: measured 1783.5 KiB (1,826,272 bytes), about 393 KiB more. That is over the
/// chip-wide 1776 KiB limit (the XIAO's `ota_1`), so the T-Deck fails at its own smaller OTA
/// slot instead ([`Board::fail_bytes`], 7920 KiB). 1848 KiB is the measured size plus 64 KiB,
/// for the URL fetcher, TLS and the web page that build on it.
/// Raised from 1848 to 1920 KiB when the Update screen was wired to the update controller: that
/// made the WiFi station, the web upload listener and its gzipped page reachable for the first
/// time, while dropping the old hotspot (`ota-ap`): measured 1855.5 KiB (1,900,064 bytes);
/// 1920 KiB keeps 64 KiB for the URL fetcher and TLS still to come.
/// Raised from 1920 to 2096 KiB for the self-update from a URL over `http` and `https`: the
/// fetcher with DNS (1893.25 KiB, 1,938,688 bytes, with `http` alone), and MbedTLS for `https`
/// (133.6 KiB more: the TLS client, ECC, RSA, X.509 parsing, the C SHA and AES code): measured
/// 2026.8 KiB (2,075,456 bytes); 2096 KiB is that plus 64 KiB, rounded up to the next 8 KiB.
/// Kept at 2096 KiB through Bluetooth upload and the live hotspot (`handheld-hotspot`): measured
/// 2072.7 KiB (2,122,464 bytes), leaving about 23 KiB.
/// Raised from 2096 to 2097 KiB for ZephCore 1.18.3's GPS guard (`gps guard`, `gps fence`,
/// `gps ref`; feature `embermesh/gps-guard`): the fix and time checks, the haversine (libm's
/// `sinf`, `cosf`, `atan2f`, `sqrtf` and their argument reduction) and the commands, 12.5 KiB:
/// measured 2,146,848 bytes against 2,134,032 before (built with the CI stand-in OTA key).
/// Raised from 2097 to 2098 KiB for the guard's review fixes and its two hardenings over
/// ZephCore (a GPS time set on an unset clock waits for the mesh or the operator to confirm it
/// before the node trusts it; the drift budget also counted from a fixed anchor): 2,148,048
/// bytes against 2,146,848 after the port, 1,200 bytes, rounded up to the next KiB.
/// Raised from 2098 to 2099 KiB for the retained clock marking a GPS time not vouched for across a warm reset: 2,148,496 bytes keyed
/// against 2,148,144 before (+352).
/// Raised from 2099 to 2105 KiB for the power saving (GPS standby, checked for silence and sent
/// again if needed; touch controller sleep with a checked wake; slower keyboard reads with the
/// screen off; the USB power display): 2,154,848 bytes keyed against 2,149,904 before, built at the
/// same path (+4,944; the image was already over the old target). The size depends on the path of
/// the checkout: the same source gave 2,154,336 to 2,154,848 bytes at three paths.
/// Raised from 2105 to 2106 KiB for the battery display following a USB plug within about 2 s
/// (faster readings with the screen on, timed settling, a hold on what is published), retried
/// keyboard light and touch sleep commands and a GPS probe at the switch-on: 2,155,408 bytes
/// keyed against 2,154,336 before, built at the same path (+1,072); 2,155,824 at another path.
/// Raised from 2106 to 2107 KiB for `wifi.keyexport` (the opt-in for the key
/// export over WiFi: its command, replies and prefs key):
/// 2,150,240 bytes keyed against 2,149,232 before (+1008).
/// Raised from 2107 to 2108 KiB for the contact dump's own room check through the link fan-out:
/// 2,150,432 bytes keyed against 2,150,352 before (+80).
/// Raised from 2,108 to 2,110 KiB for the radio preset checks (each radio's own frequency range,
/// transmit kept off after a refused preset): `lilygo_tdeck_companion` 2,153,040 bytes keyed.
/// Raised from 2110 to 2113 KiB for the read cache under littlefs and the one-mount scans of a save
/// (`em-app/lfs-cache`), which cut the main thread's stall from about 0.45 s to 0.1 s:
/// 2,153,888 bytes keyed against 2,150,240 before (+3,648).
/// Raised from 2113 to 2115 KiB for the pacing of the background card work (+1104) and the journal
/// writes during the free-space count (+208): 2,151,552 bytes keyed against 2,150,240 before.
/// Raised from 2115 to 2496 KiB for the apps from the card (`lua-apps`): the Lua interpreter with its
/// libraries, the runtime around it, reading, approving and running apps, their saved data, and the
/// UI's pages for them, with the page that asks before a message is sent: 2,554,400 bytes keyed against
/// 2,164,800 before, built at the same path (+389,600). The rest of the last KiB is for the spread
/// between checkout paths.
/// Raised from 2496 to 2499 KiB for the longer pauses after failed card writes, the "Card not
/// writable" page and the card probe: 2,556,752 bytes keyed against 2,554,400 before (+2,352).
/// Raised from 2499 to 2509 KiB for the read-only list of the card's folders (the stepped listing,
/// its way through the bridge and the UI's Files page): 2,567,712 bytes keyed against 2,558,304
/// before, built at the same path (+9,408). The rest is for the spread between checkout paths.
/// Raised from 2509 to 2511 KiB for the upload page's code box (the dash by itself, and its handling
/// of selections, cuts and composed deletions: +452 bytes gzipped in the page): 2,570,000 bytes keyed
/// against 2,569,552 before, built at the same path (+448). The rest of the last KiB is for the spread
/// between checkout paths.
/// Raised from 2511 to 2516 KiB for ZephCore 1.19.1's listen-before-talk rework, the limits on
/// forwards and the radio settings retry: 2,576,032 bytes keyed against 2,570,000 before (+6,032).
/// Raised from 2,516 to 2,527 KiB for the fixes of the 1.19.0.1 review, all of them merged:
/// `lilygo_tdeck_companion` 2,586,848 bytes keyed against 2,575,664 in CI before them (+11,184).
/// Raised from 2,527 to 2,534 KiB for the radio health check: `lilygo_tdeck_companion` 2,591,840
/// bytes keyed against 2,583,968 in CI before it (+7,872), and up to 2,593,504 with the other fixes
/// of the 1.19.0.1 review.
/// Raised from 2,534 to 2,536 KiB for the Lua apps' api 2 (the permissions `background`, `sound` and
/// `location`: their texts on the approval and details pages, three more calls, and `location.get`
/// with the position's time in the UI status): `lilygo_tdeck_companion` 2,595,264 bytes unkeyed
/// against 2,593,168 before (+2,096), built at the same path; 2,595,920 with the CI key (2,535
/// KiB). The rest of the last KiB is for the spread between checkout paths.
/// Raised from 2,536 to 2,551 KiB for the sounds of the Lua apps: the tone driver over I2S and DMA
/// (`lilygo_tdeck_companion` 2,606,320 bytes keyed with it, against 2,595,920 before, +10,400), and
/// `sound.play`, `sound.stop`, the volume with its file and the Settings page "Sound" (2,610,672 bytes
/// keyed, +4,352; 2,610,048 unkeyed). The last KiB is for the spread between checkout paths.
/// Raised from 2,551 to 2,552 KiB for the keys that close an app, Shift+$ and Alt+Backspace (the look at
/// the keyboard's keys after a Backspace, and the texts that name them): `lilygo_tdeck_companion`
/// 2,612,704 bytes keyed against 2,611,120 before (+1,584), built at the same path. The rest of the last
/// KiB is for the spread between checkout paths.
/// Raised from 2,552 to 2,562 KiB for the UI around an app that goes on in the background (the page about
/// the held trackball, the row, the mark and the texts about it, the rules for saving and for a second
/// app): `lilygo_tdeck_companion` 2,622,512 bytes keyed against 2,612,704 before (+9,808), built at the same
/// path. The rest of the last KiB is for the spread between checkout paths.
/// Raised from 2,562 to 2,570 KiB for apps that go on in the background (the second place of the running app
/// in the UI task, the app thread's pace there, the trackball's long press, and saving an app's data before a
/// restart): `lilygo_tdeck_companion` 2,630,352 bytes keyed against 2,622,512 before (+7,840), built at the
/// same path. The last KiB is for the spread between checkout paths.
/// Raised from 2,570 to 2,572 KiB for the end of an app in a restart (its data is loaded again if its last
/// save needs that, and no other app opens then), the reason that is given for an end, and the rests of an app
/// in the background, which do not count as its work: `lilygo_tdeck_companion` 2,632,736 bytes keyed against
/// 2,630,928 before (+1,808), built at the same path; 2,632,128 unkeyed. The rest of the last KiB is for the
/// spread between checkout paths.
/// Still 2,572 KiB with the second strip buffer of the display (the next strip is prepared while one is
/// sent): `lilygo_tdeck_companion` 2,633,168 bytes keyed against 2,632,736 before (+432), built at the same
/// path; 2,632,560 unkeyed.
/// Raised from 2,572 to 2,576 KiB for ZephCore 1.19.2's radio changes (recalibration on temperature
/// drift, the paused backoff, one resend): `lilygo_tdeck_companion` 2,636,912 bytes keyed against
/// 2,633,328 before (+3,584). A release build can be 400 bytes larger.
/// Raised from 2,576 to 2,577 KiB for low-battery mode (`lowbatt` and `eco`, the shared deep-sleep
/// code): `lilygo_tdeck_companion` 2,637,664 bytes keyed against 2,636,912 before (+752). A release
/// build can be 400 bytes larger.
const ESP_TDECK_TARGET: u32 = 2577;
// The LilyGo T-Beam 1W targets (KiB): each is the first build of the image it covers (or the
// larger of two), measured with the CI stand-in OTA key, rounded up to the next KiB. The board adds
// to the RAK3112's images the PA fan task with the thermistor's ADC2 reading and its calibration
// (about 2.7 KB), the fan commands (`pa-fan`, about 2.6 KB), the battery reading on ADC1 (about
// 1.6 KB), the ADC lends of the entropy source and the eFuse PSRAM guard: about 14 KB on the
// repeater.
/// Warn target (KiB) of the T-Beam 1W companion (BLE, the OTA hotspot and the companion's WiFi):
/// measured 1,290,464 bytes (1260.2 KiB), with the external-PA drive setting.
/// Raised from 1261 to 1262 KiB for the mesh time sync's admission cap and vouch cutoff:
/// 1,291,360 bytes keyed against 1,291,088 (+272).
/// Raised from 1262 to 1263 KiB for `wifi.keyexport` (the opt-in for the key
/// export over WiFi: its command, replies and prefs key):
/// 1,292,608 bytes keyed against 1,291,600 before (+1008).
/// Raised from 1263 to 1264 KiB for switching between an app and typed commands on a port without
/// DTR: 1,293,488 bytes keyed against 1,293,024 before (+464).
/// Raised from 1,264 to 1,265 KiB for the radio preset checks (each radio's own frequency range,
/// transmit kept off after a refused preset): `lilygo_tbeam_1w_companion` 1,295,232 bytes keyed.
/// Raised from 1,265 to 1,267 KiB for the second TCP socket that lets an app's new connection
/// replace a quiet one from its address: `lilygo_tbeam_1w_companion` 1,296,656 bytes keyed
/// against 1,295,232.
/// Raised from 1,267 to 1,268 KiB for the smoltcp patch that sends a TCP reset when the
/// neighbor is unknown: `lilygo_tbeam_1w_companion` 1,297,728 bytes keyed, 320 over the target.
/// Raised from 1268 to 1274 KiB for ZephCore 1.19.1's listen-before-talk rework, the limits on
/// forwards and the radio settings retry: `lilygo_tbeam_1w_companion` 1,303,760
/// bytes keyed against 1,297,696 in CI before it (+6,064).
/// Raised from 1,274 to 1,279 KiB for the fixes of the 1.19.0.1 review, all of them merged:
/// `lilygo_tbeam_1w_companion` 1,308,624 bytes keyed against 1,303,584 in CI before them (+5,040).
/// Raised from 1,279 to 1,285 KiB for the radio health check: `lilygo_tbeam_1w_companion` 1,311,280
/// bytes keyed against 1,303,584 in CI before it (+7,696), and up to 1,315,360 with the other fixes
/// of the 1.19.0.1 review.
/// Raised from 1,285 to 1,286 KiB for release builds, which were up to 400 bytes larger than CI's in
/// v1.19.0.1-rc.8: `lilygo_tbeam_1w_companion` 1,316,144 bytes there against 1,315,744 in CI (+400),
/// 304 over the old target, which stopped that release.
/// Raised from 1,286 to 1,287 KiB for the v1.19.0.1 release build: `lilygo_tbeam_1w_companion`
/// 1,316,320 bytes in CI, and a release build was 400 larger in v1.19.0.1-rc.8, which left 144.
/// Raised from 1,287 to 1,288 KiB for the fixes of ZephCore 1.19.2 (long-path and uncut replies,
/// checked `set` values, the offline queue): `lilygo_tbeam_1w_companion` 1,317,504 bytes keyed
/// against 1,316,560 before (+944). A release build can be 400 bytes larger.
/// Raised from 1,288 to 1,291 KiB for ZephCore 1.19.2's radio changes (recalibration on temperature
/// drift, the paused backoff, one resend): `lilygo_tbeam_1w_companion` 1,321,184 bytes keyed
/// against 1,317,488 before (+3,696). A release build can be 400 bytes larger.
/// Raised from 1,291 to 1,292 KiB for low-battery mode (`lowbatt` and `eco`, the shared deep-sleep
/// code): `lilygo_tbeam_1w_companion` 1,322,144 bytes keyed against 1,321,184 before (+960). A
/// release build can be 400 bytes larger.
const TBEAM_1W_COMPANION_TARGET: u32 = 1292;
/// Warn target (KiB) of the T-Beam 1W repeater and room server (the OTA hotspot, light sleep):
/// measured the repeater 897,424 bytes (876.4 KiB), which sets it, the room server 877,520.
/// Raised from 877 to 878 KiB for the retained clock keeping a restored GPS time unvouched through boot (the mark recorded before the clock is set, and the sink told each set's source): the repeater 898,112 bytes keyed against 897,920 (+192).
/// Raised from 878 to 881 KiB for the radio preset checks (each radio's own frequency range,
/// transmit kept off after a refused preset): `lilygo_tbeam_1w_repeater` 900,992 bytes keyed
/// against 898,784.
/// Raised from 881 to 885 KiB, the raises for ZephCore 1.19.1's listen-before-talk rework and
/// the limits on forwards added up: `lilygo_tbeam_1w_repeater` 905,648 bytes keyed
/// against 901,056.
/// Raised from 885 to 888 KiB for the fixes of the 1.19.0.1 review, all of them merged:
/// `lilygo_tbeam_1w_repeater` 908,736 bytes keyed against 904,672 in CI before them (+4,064).
/// Raised from 888 to 898 KiB for the radio health check: `lilygo_tbeam_1w_repeater` 915,760 bytes
/// keyed against 907,552 in CI before it (+8,208), and up to 918,480 with the other fixes of the
/// 1.19.0.1 review.
/// Raised from 898 to 899 KiB for ZephCore 1.19.2's request filter (sweepers, the seven-day rule,
/// the new table file): `lilygo_tbeam_1w_repeater` 919,568 bytes keyed against 917,776 before
/// (+1,792). A release build can be 400 bytes larger.
/// Raised from 899 to 902 KiB for ZephCore 1.19.2's radio changes (recalibration on temperature
/// drift, the paused backoff, one resend): `lilygo_tbeam_1w_repeater` 922,592 bytes keyed against
/// 919,568 before (+3,024). A release build can be 400 bytes larger.
/// Raised from 902 to 907 KiB for low-battery mode (`lowbatt` and `eco`, the shared deep-sleep
/// code): `lilygo_tbeam_1w_repeater` 927,616 bytes keyed against 922,592 before (+5,024). A release
/// build can be 400 bytes larger.
const TBEAM_1W_OTA_SLEEP_TARGET: u32 = 907;
/// Warn target (KiB) of the T-Beam 1W sensor (light sleep): measured 461,952 bytes (451.1 KiB).
/// Raised from 452 to 453 KiB for the retained clock keeping a restored GPS time unvouched through boot (the mark recorded before the clock is set, and the sink told each set's source): 463,024 bytes keyed against 462,832 (+192).
/// Raised from 453 to 456 KiB for the radio preset checks (each radio's own frequency range,
/// transmit kept off after a refused preset): `lilygo_tbeam_1w_sensor` 466,128 bytes keyed
/// against 463,552.
/// Raised from 456 to 461 KiB, the raises for ZephCore 1.19.1's listen-before-talk rework and
/// the limits on forwards added up: `lilygo_tbeam_1w_sensor` 470,912 bytes keyed
/// against 466,160.
/// Raised from 461 to 464 KiB for the fixes of the 1.19.0.1 review, all of them merged:
/// `lilygo_tbeam_1w_sensor` 473,792 bytes keyed against 469,664 in CI before them (+4,128).
/// Raised from 464 to 473 KiB for the radio health check: `lilygo_tbeam_1w_sensor` 480,800 bytes
/// keyed against 472,848 in CI before it (+7,952), and up to 483,328 with the other fixes of the
/// 1.19.0.1 review.
/// Raised from 473 to 474 KiB for ZephCore 1.19.2's radio changes (recalibration on temperature
/// drift, the paused backoff, one resend): `lilygo_tbeam_1w_sensor` 484,832 bytes keyed against
/// 482,288 before (+2,544). A release build can be 400 bytes larger.
/// Raised from 474 to 479 KiB for low-battery mode (`lowbatt` and `eco`, the shared deep-sleep
/// code): `lilygo_tbeam_1w_sensor` 489,296 bytes keyed against 484,832 before (+4,464). A release
/// build can be 400 bytes larger.
const TBEAM_1W_SENSOR_SLEEP_TARGET: u32 = 479;
/// Warn target (KiB) of the T-Beam 1W KISS modem: measured 308,320 bytes (301.1 KiB).
/// Raised from 302 to 303 KiB for the radio preset checks (each radio's own frequency range,
/// transmit kept off after a refused preset): `lilygo_tbeam_1w_kiss` 309,680 bytes keyed
/// against 309,184.
/// Raised from 303 to 305 KiB, the raises for ZephCore 1.19.1's listen-before-talk rework and
/// the limits on forwards added up: `lilygo_tbeam_1w_kiss` 311,328 bytes keyed
/// against 309,360.
/// Raised from 305 to 311 KiB for the radio health check: `lilygo_tbeam_1w_kiss` 317,312 bytes
/// keyed against 309,760 in CI before it (+7,552), and up to 317,312 with the other fixes of the
/// 1.19.0.1 review.
/// Raised from 311 to 312 KiB for ZephCore 1.19.2's radio changes (recalibration on temperature
/// drift, the paused backoff, one resend): `lilygo_tbeam_1w_kiss` 318,576 bytes keyed against
/// 317,152 before (+1,424). A release build can be 400 bytes larger.
const TBEAM_1W_TARGET: u32 = 312;
/// Warn target (KiB) of the T-Beam 1W observer: measured 1,029,216 bytes (1005.1 KiB).
/// Raised from 1006 to 1007 KiB for the retained clock's unvouched GPS time marking in the shared
/// clock code: CI measured 1,030,240 bytes at the warm-reset marking (96 bytes over), and keeping
/// the mark through boot adds 192 (1,030,320 against 1,030,128 locally, keyed).
/// Raised from 1,007 to 1,009 KiB for the radio preset checks (each radio's own frequency range,
/// transmit kept off after a refused preset): `lilygo_tbeam_1w_observer` 1,032,800 bytes keyed
/// against 1,030,928.
/// Raised from 1009 to 1011 KiB, the raises for ZephCore 1.19.1's listen-before-talk rework and
/// the limits on forwards added up: `lilygo_tbeam_1w_observer` 1,034,880 bytes keyed
/// against 1,032,224.
/// Raised from 1,011 to 1,012 KiB for the fixes of the 1.19.0.1 review, all of them merged:
/// `lilygo_tbeam_1w_observer` 1,035,408 bytes keyed against 1,034,704 in CI before them (+704).
/// Raised from 1,012 to 1,019 KiB for the radio health check: `lilygo_tbeam_1w_observer` 1,042,784
/// bytes keyed against 1,034,704 in CI before it (+8,080), and up to 1,042,784 with the other fixes
/// of the 1.19.0.1 review.
/// Raised from 1,019 to 1,021 KiB for ZephCore 1.19.2's radio changes (recalibration on temperature
/// drift, the paused backoff, one resend): `lilygo_tbeam_1w_observer` 1,044,880 bytes keyed against
/// 1,043,008 before (+1,872). A release build can be 400 bytes larger.
/// Raised from 1,021 to 1,022 KiB for low-battery mode (`lowbatt` and `eco`, the shared deep-sleep
/// code): `lilygo_tbeam_1w_observer` 1,045,760 bytes keyed against 1,044,880 before (+880). A
/// release build can be 400 bytes larger.
const TBEAM_1W_OBSERVER_TARGET: u32 = 1022;
/// Warn target (KiB) of the T-Beam 1W uplink repeater and room server: measured the repeater
/// 1,162,592 bytes (1135.3 KiB), which sets it, the room server 1,143,376. Raised 1 KiB for the
/// GPS vouch's majority and tenure checks and the GPS signing ceiling (+32 bytes, the keyed
/// repeater 1,163,280 bytes, 1136.02 KiB). Raised from 1137 to 1138 KiB for keeping a restored GPS
/// time unvouched through boot and the time-sync slot cap: CI measured the keyed repeater at
/// 1,164,352 bytes (64 bytes over).
/// Raised from 1,138 to 1,141 KiB for the radio preset checks (each radio's own frequency range,
/// transmit kept off after a refused preset): `lilygo_tbeam_1w_repeater_uplink` 1,167,264 bytes keyed
/// against 1,164,832.
/// Raised from 1141 to 1145 KiB, the raises for ZephCore 1.19.1's listen-before-talk rework and
/// the limits on forwards added up: `lilygo_tbeam_1w_repeater_uplink` 1,172,096 bytes keyed
/// against 1,167,376.
/// Raised from 1,145 to 1,149 KiB for the fixes of the 1.19.0.1 review, all of them merged:
/// `lilygo_tbeam_1w_repeater_uplink` 1,176,064 bytes keyed against 1,171,664 in CI before them
/// (+4,400).
/// Raised from 1,149 to 1,159 KiB for the radio health check: `lilygo_tbeam_1w_repeater_uplink`
/// 1,183,280 bytes keyed against 1,175,024 in CI before it (+8,256), and up to 1,185,552 with the
/// other fixes of the 1.19.0.1 review.
/// Raised from 1,159 to 1,160 KiB for ZephCore 1.19.2's request filter (sweepers, the seven-day
/// rule, the new table file): `lilygo_tbeam_1w_repeater_uplink` 1,187,424 bytes keyed against
/// 1,185,312 before (+2,112). A release build can be 400 bytes larger.
/// Raised from 1,160 to 1,163 KiB for ZephCore 1.19.2's radio changes (recalibration on temperature
/// drift, the paused backoff, one resend): `lilygo_tbeam_1w_repeater_uplink` 1,190,208 bytes keyed
/// against 1,187,424 before (+2,784). A release build can be 400 bytes larger.
/// Raised from 1,163 to 1,169 KiB for low-battery mode (`lowbatt` and `eco`, the shared deep-sleep
/// code): `lilygo_tbeam_1w_repeater_uplink` 1,195,664 bytes keyed against 1,190,208 before
/// (+5,456). A release build can be 400 bytes larger.
const TBEAM_1W_UPLINK_TARGET: u32 = 1169;
/// Warn target (KiB) of the T-Beam 1W RS-232 bridge repeater: measured 911,616 bytes (890.3 KiB).
/// Raised from 891 to 892 KiB for the retained clock marking a GPS time not vouched for across a warm reset (with the advert hold before it):
/// 912,992 bytes keyed against 912,352 before (+640).
/// Raised from 892 to 893 KiB for the mesh time sync's admission cap and vouch cutoff: 913,664
/// bytes keyed against 913,200 (+464).
/// Raised from 893 to 895 KiB for the radio preset checks (each radio's own frequency range,
/// transmit kept off after a refused preset): `lilygo_tbeam_1w_repeater_bridge_rs232` 915,760 bytes keyed
/// against 914,080.
/// Raised from 895 to 899 KiB, the raises for ZephCore 1.19.1's listen-before-talk rework and
/// the limits on forwards added up: `lilygo_tbeam_1w_repeater_bridge_rs232` 920,256 bytes keyed
/// against 915,824.
/// Raised from 899 to 902 KiB for the fixes of the 1.19.0.1 review, all of them merged:
/// `lilygo_tbeam_1w_repeater_bridge_rs232` 923,264 bytes keyed against 919,312 in CI before them
/// (+3,952).
/// Raised from 902 to 912 KiB for the radio health check: `lilygo_tbeam_1w_repeater_bridge_rs232`
/// 930,240 bytes keyed against 922,096 in CI before it (+8,144), and up to 932,784 with the other
/// fixes of the 1.19.0.1 review.
/// Raised from 912 to 913 KiB for ZephCore 1.19.2's request filter (sweepers, the seven-day rule,
/// the new table file): `lilygo_tbeam_1w_repeater_bridge_rs232` 934,448 bytes keyed against 932,528
/// before (+1,920). A release build can be 400 bytes larger.
/// Raised from 913 to 916 KiB for ZephCore 1.19.2's radio changes (recalibration on temperature
/// drift, the paused backoff, one resend): `lilygo_tbeam_1w_repeater_bridge_rs232` 937,440 bytes
/// keyed against 934,448 before (+2,992). A release build can be 400 bytes larger.
/// Raised from 916 to 921 KiB for low-battery mode (`lowbatt` and `eco`, the shared deep-sleep
/// code): `lilygo_tbeam_1w_repeater_bridge_rs232` 942,560 bytes keyed against 937,440 before
/// (+5,120). A release build can be 400 bytes larger.
const TBEAM_1W_BRIDGE_RS232_TARGET: u32 = 921;
/// Warn target (KiB) of the T-Beam 1W ESP-NOW bridge repeater: measured 916,752 bytes
/// (895.3 KiB). Raised 1 KiB for the advert hold while a GPS time is not vouched for and the
/// GPS window on an unset clock (+128 bytes, keyed 917,568 bytes, 896.06 KiB).
/// Raised from 897 to 898 KiB for the mesh time sync's vouch cutoff and the advert hold's end:
/// 918,736 bytes keyed against 918,064 before both (+448, then +224).
/// Raised from 898 to 900 KiB for the radio preset checks (each radio's own frequency range,
/// transmit kept off after a refused preset): `lilygo_tbeam_1w_repeater_bridge_espnow` 920,912 bytes keyed
/// against 918,928.
/// Raised from 900 to 903 KiB, the raises for ZephCore 1.19.1's listen-before-talk rework and
/// the limits on forwards added up: `lilygo_tbeam_1w_repeater_bridge_espnow` 925,616 bytes keyed
/// against 921,088.
/// Raised from 903 to 905 KiB because the merge with the radio settings retry takes more than
/// the sum of both: `lilygo_tbeam_1w_repeater_bridge_espnow` 925,616 bytes keyed.
/// Raised from 905 to 908 KiB for the fixes of the 1.19.0.1 review, all of them merged:
/// `lilygo_tbeam_1w_repeater_bridge_espnow` 928,464 bytes keyed against 924,528 in CI before them
/// (+3,936).
/// Raised from 908 to 917 KiB for the radio health check: `lilygo_tbeam_1w_repeater_bridge_espnow`
/// 935,280 bytes keyed against 927,296 in CI before it (+7,984), and up to 937,808 with the other
/// fixes of the 1.19.0.1 review.
/// Raised from 917 to 918 KiB for ZephCore 1.19.2's request filter (sweepers, the seven-day rule,
/// the new table file): `lilygo_tbeam_1w_repeater_bridge_espnow` 939,264 bytes keyed against
/// 937,376 before (+1,888). A release build can be 400 bytes larger.
/// Raised from 918 to 921 KiB for ZephCore 1.19.2's radio changes (recalibration on temperature
/// drift, the paused backoff, one resend): `lilygo_tbeam_1w_repeater_bridge_espnow` 942,320 bytes
/// keyed against 939,264 before (+3,056). A release build can be 400 bytes larger.
/// Raised from 921 to 926 KiB for low-battery mode (`lowbatt` and `eco`, the shared deep-sleep
/// code): `lilygo_tbeam_1w_repeater_bridge_espnow` 947,520 bytes keyed against 942,320 before
/// (+5,200). A release build can be 400 bytes larger.
const TBEAM_1W_BRIDGE_ESPNOW_TARGET: u32 = 926;

// The Station G2 and T-Beam Supreme targets (KiB) are those of the closest older image. The first
// keyed builds measured 3 to 32 KiB below them.
/// Station G2 companion: the T-Beam 1W's.
const STATION_G2_COMPANION_TARGET: u32 = TBEAM_1W_COMPANION_TARGET;
/// Station G2 repeater and room server (the OTA hotspot, light sleep): the T-Beam 1W's.
const STATION_G2_OTA_SLEEP_TARGET: u32 = TBEAM_1W_OTA_SLEEP_TARGET;
/// Station G2 sensor (light sleep): the T-Beam 1W's.
const STATION_G2_SENSOR_SLEEP_TARGET: u32 = TBEAM_1W_SENSOR_SLEEP_TARGET;
/// Station G2 KISS modem: the T-Beam 1W's.
const STATION_G2_TARGET: u32 = TBEAM_1W_TARGET;
/// Station G2 observer: the T-Beam 1W's.
const STATION_G2_OBSERVER_TARGET: u32 = TBEAM_1W_OBSERVER_TARGET;
/// Station G2 uplink repeater and room server: the T-Beam 1W's.
const STATION_G2_UPLINK_TARGET: u32 = TBEAM_1W_UPLINK_TARGET;
/// Station G2 ESP-NOW bridge repeater: the T-Beam 1W's.
const STATION_G2_BRIDGE_ESPNOW_TARGET: u32 = TBEAM_1W_BRIDGE_ESPNOW_TARGET;
/// T-Beam Supreme companion (BLE and the OTA hotspot): the Heltec V3's.
const TBEAM_SUPREME_COMPANION_TARGET: u32 = HELTEC_V3_COMPANION_TARGET;
/// T-Beam Supreme repeater and room server (the OTA hotspot, light sleep): the T-Beam 1W's.
const TBEAM_SUPREME_OTA_SLEEP_TARGET: u32 = TBEAM_1W_OTA_SLEEP_TARGET;
/// T-Beam Supreme sensor (light sleep): the T-Beam 1W's.
const TBEAM_SUPREME_SENSOR_SLEEP_TARGET: u32 = TBEAM_1W_SENSOR_SLEEP_TARGET;
/// T-Beam Supreme KISS modem: the T-Beam 1W's.
const TBEAM_SUPREME_TARGET: u32 = TBEAM_1W_TARGET;
/// T-Beam Supreme observer: the Heltec V3's.
const TBEAM_SUPREME_OBSERVER_TARGET: u32 = HELTEC_V3_OBSERVER_TARGET;

use Board::{
    ElecrowThinkNodeM1, ElecrowThinkNodeM3, HeltecT1, HeltecT096, HeltecT114, HeltecV3, HeltecV4,
    HeltecV4R8, LilygoTbeam1w, LilygoTbeamSupreme, LilygoTdeck, LilygoTechoLite, Rak3112, Rak3401,
    Rak4631, RakWismeshTag, SeeedSensecapSolar, SeeedT1000e, SeeedWioTrackerL1, StationG2, Techo,
    Xiao, Xiao54, Xiao54Lr2021, XiaoEsp32s3,
};
use Role::{
    Bringup, Companion, Kiss, Maint, Observer, P256Selftest, Repeater, RepeaterBridgeEspnow,
    RepeaterBridgeRs232, RepeaterUplink, RoomServer, RoomServerUplink, Sensor, Wipe,
};

const DISPLAY_EPD_GPS: &[Feature] = &[Feature::Qspi, Feature::Display, Feature::Epd, Feature::Gps];
/// The T-Echo Lite's: its own panel size, no external flash.
const LITE_EPD_GPS: &[Feature] = &[
    Feature::Display,
    Feature::Epd,
    Feature::Epd192x176,
    Feature::Gps,
];

/// Every image, in build order. Each image is its own cargo invocation.
///
/// The feature sets of the ESP32-S3 are rows here: an image is a board, a role, a `fw-esp` binary
/// and the Cargo features it builds with. An optional feature set is a further row per board
/// (as `repeater-uplink` is the `repeater` with feature `wifi`): add a [`Role`] (whose
/// [`Role::base`] is the node role it runs, so OTA packages stay interchangeable), a `fw-esp`
/// binary with its `[[bin]]` entry, and the row's size target.
pub const IMAGES: [Image; 172] = [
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
    // The repeater with the RS-232 bridge, released while `BRIDGE_RELEASED` (not on the RAK3112). The
    // role's size target, as the plain repeaters: the first builds measured 274 KiB (XIAO) and
    // 266 KiB (RAK3401), 10 KiB above the plain repeaters, with 5.6 KiB more static RAM (the
    // bridge's seen table, the queues and the UART buffers).
    img(
        Xiao,
        RepeaterBridgeRs232,
        "xiao_nrf52840_repeater_bridge_rs232",
        &[Feature::Qspi, Feature::Rs232Bridge],
        XIAO_BASE,
        450,
    ),
    img(
        Rak3401,
        RepeaterBridgeRs232,
        "rak3401_1w_repeater_bridge_rs232",
        &[Feature::Rs232Bridge],
        S140V6_BASE,
        450,
    ),
    // The RAK4631 WisBlock core: released (tested on hardware as a repeater). Its
    // images carry the WisBlock environment sensors (`env-sensors`); size targets are the
    // role targets, as the RAK3401's and the T1's.
    img(
        Rak4631,
        Companion,
        "rak4631_companion",
        &[Feature::EnvSensors],
        S140V6_BASE,
        560,
    ),
    img(
        Rak4631,
        Repeater,
        "rak4631_repeater",
        &[Feature::EnvSensors],
        S140V6_BASE,
        450,
    ),
    img(
        Rak4631,
        RoomServer,
        "rak4631_room_server",
        &[Feature::EnvSensors],
        S140V6_BASE,
        360,
    ),
    img(
        Rak4631,
        Sensor,
        "rak4631_sensor",
        &[Feature::EnvSensors],
        S140V6_BASE,
        360,
    ),
    img(
        Rak4631,
        Kiss,
        "rak4631_kiss",
        &[Feature::EnvSensors],
        S140V6_BASE,
        240,
    ),
    // The Heltec Mesh Node T096: released, as the T1, with the T1's feature sets (the companion
    // with the TFT UI, GPS on every role but KISS) and size targets.
    img(
        HeltecT096,
        Companion,
        "heltec_t096_companion",
        &[Feature::Display, Feature::Gps],
        S140V6_BASE,
        600,
    ),
    img(
        HeltecT096,
        Repeater,
        "heltec_t096_repeater",
        &[Feature::Gps],
        S140V6_BASE,
        450,
    ),
    img(
        HeltecT096,
        RoomServer,
        "heltec_t096_room_server",
        &[Feature::Gps],
        S140V6_BASE,
        360,
    ),
    img(
        HeltecT096,
        Sensor,
        "heltec_t096_sensor",
        &[Feature::Gps],
        S140V6_BASE,
        360,
    ),
    img(HeltecT096, Kiss, "heltec_t096_kiss", &[], S140V6_BASE, 240),
    // The Seeed T1000-E tracker (LR1110): released (tested on hardware as a companion).
    // S140 7.3.0 like the XIAO nRF52840, so the app starts at 0x27000. Companion and repeater only.
    img(
        SeeedT1000e,
        Companion,
        "seeed_t1000e_companion",
        &[Feature::Lr1110, Feature::Gps],
        XIAO_BASE,
        560,
    ),
    img(
        SeeedT1000e,
        Repeater,
        "seeed_t1000e_repeater",
        &[Feature::Lr1110, Feature::Gps],
        XIAO_BASE,
        450,
    ),
    // Dev only, never shipped: the T1000-E bring-up (radio, battery, GPS, button; never transmits).
    img(
        SeeedT1000e,
        Bringup,
        "bringup_t1000e",
        &[Feature::Lr1110, Feature::Gps],
        XIAO_BASE,
        0,
    ),
    // The Seeed SenseCAP Solar Node P1: released, marked untested (`Board::status`). The XIAO
    // nRF52840's SoftDevice and app base (0x27000) and external flash (`qspi` on every image), GPS
    // on every role but KISS; the role size targets.
    img(
        SeeedSensecapSolar,
        Companion,
        "seeed_sensecap_solar_companion",
        &[Feature::Qspi, Feature::Gps],
        XIAO_BASE,
        560,
    ),
    img(
        SeeedSensecapSolar,
        Repeater,
        "seeed_sensecap_solar_repeater",
        &[Feature::Qspi, Feature::Gps],
        XIAO_BASE,
        450,
    ),
    img(
        SeeedSensecapSolar,
        RoomServer,
        "seeed_sensecap_solar_room_server",
        &[Feature::Qspi, Feature::Gps],
        XIAO_BASE,
        360,
    ),
    img(
        SeeedSensecapSolar,
        Sensor,
        "seeed_sensecap_solar_sensor",
        &[Feature::Qspi, Feature::Gps],
        XIAO_BASE,
        360,
    ),
    img(
        SeeedSensecapSolar,
        Kiss,
        "seeed_sensecap_solar_kiss",
        &[Feature::Qspi],
        XIAO_BASE,
        240,
    ),
    // The Heltec Mesh Node T114: released, marked untested. Headless (no `display`), GPS on every
    // role but KISS; the role size targets of a board without a screen.
    img(
        HeltecT114,
        Companion,
        "heltec_t114_companion",
        &[Feature::Gps],
        S140V6_BASE,
        560,
    ),
    img(
        HeltecT114,
        Repeater,
        "heltec_t114_repeater",
        &[Feature::Gps],
        S140V6_BASE,
        450,
    ),
    img(
        HeltecT114,
        RoomServer,
        "heltec_t114_room_server",
        &[Feature::Gps],
        S140V6_BASE,
        360,
    ),
    img(
        HeltecT114,
        Sensor,
        "heltec_t114_sensor",
        &[Feature::Gps],
        S140V6_BASE,
        360,
    ),
    img(HeltecT114, Kiss, "heltec_t114_kiss", &[], S140V6_BASE, 240),
    // The Seeed Wio Tracker L1: released, marked untested. Headless, with the external flash
    // (`qspi` on every image), the Grove environment sensors (`env-sensors`, as the RAK4631) and
    // GPS on every role but KISS; the role size targets of a board without a screen.
    img(
        SeeedWioTrackerL1,
        Companion,
        "seeed_wio_tracker_l1_companion",
        &[Feature::Qspi, Feature::Gps, Feature::EnvSensors],
        XIAO_BASE,
        560,
    ),
    img(
        SeeedWioTrackerL1,
        Repeater,
        "seeed_wio_tracker_l1_repeater",
        &[Feature::Qspi, Feature::Gps, Feature::EnvSensors],
        XIAO_BASE,
        450,
    ),
    img(
        SeeedWioTrackerL1,
        RoomServer,
        "seeed_wio_tracker_l1_room_server",
        &[Feature::Qspi, Feature::Gps, Feature::EnvSensors],
        XIAO_BASE,
        360,
    ),
    img(
        SeeedWioTrackerL1,
        Sensor,
        "seeed_wio_tracker_l1_sensor",
        &[Feature::Qspi, Feature::Gps, Feature::EnvSensors],
        XIAO_BASE,
        360,
    ),
    img(
        SeeedWioTrackerL1,
        Kiss,
        "seeed_wio_tracker_l1_kiss",
        &[Feature::Qspi, Feature::EnvSensors],
        XIAO_BASE,
        240,
    ),
    // The RAK WisMesh Tag: released, marked untested. No screen, external flash or environment
    // sensors; GPS on every role but KISS.
    img(
        RakWismeshTag,
        Companion,
        "rak_wismesh_tag_companion",
        &[Feature::Gps],
        S140V6_BASE,
        560,
    ),
    img(
        RakWismeshTag,
        Repeater,
        "rak_wismesh_tag_repeater",
        &[Feature::Gps],
        S140V6_BASE,
        450,
    ),
    img(
        RakWismeshTag,
        RoomServer,
        "rak_wismesh_tag_room_server",
        &[Feature::Gps],
        S140V6_BASE,
        360,
    ),
    img(
        RakWismeshTag,
        Sensor,
        "rak_wismesh_tag_sensor",
        &[Feature::Gps],
        S140V6_BASE,
        360,
    ),
    img(
        RakWismeshTag,
        Kiss,
        "rak_wismesh_tag_kiss",
        &[],
        S140V6_BASE,
        240,
    ),
    // The Elecrow ThinkNode M3 (LR1110): released, marked untested. No screen or external flash;
    // GPS on every node role but KISS; the role size targets of a board without a screen.
    img(
        ElecrowThinkNodeM3,
        Companion,
        "elecrow_thinknode_m3_companion",
        &[Feature::Lr1110, Feature::Gps],
        S140V6_BASE,
        560,
    ),
    img(
        ElecrowThinkNodeM3,
        Repeater,
        "elecrow_thinknode_m3_repeater",
        &[Feature::Lr1110, Feature::Gps],
        S140V6_BASE,
        450,
    ),
    img(
        ElecrowThinkNodeM3,
        RoomServer,
        "elecrow_thinknode_m3_room_server",
        &[Feature::Lr1110, Feature::Gps],
        S140V6_BASE,
        360,
    ),
    img(
        ElecrowThinkNodeM3,
        Sensor,
        "elecrow_thinknode_m3_sensor",
        &[Feature::Lr1110, Feature::Gps],
        S140V6_BASE,
        360,
    ),
    img(
        ElecrowThinkNodeM3,
        Kiss,
        "elecrow_thinknode_m3_kiss",
        &[Feature::Lr1110],
        S140V6_BASE,
        240,
    ),
    // The Elecrow ThinkNode M1: released, marked untested. The T-Echo's screen, GPS, external flash
    // and size targets.
    img(
        ElecrowThinkNodeM1,
        Companion,
        "elecrow_thinknode_m1_companion",
        DISPLAY_EPD_GPS,
        S140V6_BASE,
        600,
    ),
    img(
        ElecrowThinkNodeM1,
        Repeater,
        "elecrow_thinknode_m1_repeater",
        DISPLAY_EPD_GPS,
        S140V6_BASE,
        450,
    ),
    img(
        ElecrowThinkNodeM1,
        RoomServer,
        "elecrow_thinknode_m1_room_server",
        &[Feature::Qspi, Feature::Gps],
        S140V6_BASE,
        360,
    ),
    img(
        ElecrowThinkNodeM1,
        Sensor,
        "elecrow_thinknode_m1_sensor",
        &[Feature::Qspi, Feature::Gps],
        S140V6_BASE,
        360,
    ),
    img(
        ElecrowThinkNodeM1,
        Kiss,
        "elecrow_thinknode_m1_kiss",
        &[Feature::Qspi],
        S140V6_BASE,
        240,
    ),
    // The LilyGo T-Echo Lite: released, marked untested. The T-Echo's roles and size targets, with
    // its own screen size and without the external flash.
    img(
        LilygoTechoLite,
        Companion,
        "lilygo_techo_lite_companion",
        LITE_EPD_GPS,
        S140V6_BASE,
        600,
    ),
    img(
        LilygoTechoLite,
        Repeater,
        "lilygo_techo_lite_repeater",
        LITE_EPD_GPS,
        S140V6_BASE,
        450,
    ),
    img(
        LilygoTechoLite,
        RoomServer,
        "lilygo_techo_lite_room_server",
        &[Feature::Gps],
        S140V6_BASE,
        360,
    ),
    img(
        LilygoTechoLite,
        Sensor,
        "lilygo_techo_lite_sensor",
        &[Feature::Gps],
        S140V6_BASE,
        360,
    ),
    img(
        LilygoTechoLite,
        Kiss,
        "lilygo_techo_lite_kiss",
        &[],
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
    img(Rak4631, Maint, "rak4631_maint", &[], S140V6_BASE, 48),
    img(HeltecT096, Maint, "heltec_t096_maint", &[], S140V6_BASE, 48),
    img(SeeedT1000e, Maint, "seeed_t1000e_maint", &[], XIAO_BASE, 48),
    img(
        SeeedSensecapSolar,
        Maint,
        "seeed_sensecap_solar_maint",
        &[Feature::Qspi],
        XIAO_BASE,
        48,
    ),
    img(HeltecT114, Maint, "heltec_t114_maint", &[], S140V6_BASE, 48),
    img(
        SeeedWioTrackerL1,
        Maint,
        "seeed_wio_tracker_l1_maint",
        &[Feature::Qspi],
        XIAO_BASE,
        48,
    ),
    img(
        RakWismeshTag,
        Maint,
        "rak_wismesh_tag_maint",
        &[],
        S140V6_BASE,
        48,
    ),
    img(
        ElecrowThinkNodeM3,
        Maint,
        "elecrow_thinknode_m3_maint",
        &[],
        S140V6_BASE,
        48,
    ),
    img(
        ElecrowThinkNodeM1,
        Maint,
        "elecrow_thinknode_m1_maint",
        &[Feature::Qspi],
        S140V6_BASE,
        48,
    ),
    img(
        LilygoTechoLite,
        Maint,
        "lilygo_techo_lite_maint",
        &[],
        S140V6_BASE,
        48,
    ),
    img(
        Techo,
        Maint,
        "lilygo_techo_maint",
        &[Feature::Qspi],
        S140V6_BASE,
        48,
    ),
    // Tool images: the wipe image, one per nRF52840 board. Warn-only size gate. The XIAO, the
    // T-Echo, the SenseCAP Solar Node, the Wio Tracker L1 and the ThinkNode M1 carry the external flash driver (the wipe clears it when its JEDEC id matches).
    img(
        Xiao,
        Wipe,
        "xiao_nrf52840_wipe",
        &[Feature::Qspi],
        XIAO_BASE,
        48,
    ),
    img(HeltecT1, Wipe, "heltec_t1_wipe", &[], S140V6_BASE, 48),
    img(Rak3401, Wipe, "rak3401_1w_wipe", &[], S140V6_BASE, 48),
    img(Rak4631, Wipe, "rak4631_wipe", &[], S140V6_BASE, 48),
    img(HeltecT096, Wipe, "heltec_t096_wipe", &[], S140V6_BASE, 48),
    img(SeeedT1000e, Wipe, "seeed_t1000e_wipe", &[], XIAO_BASE, 48),
    img(
        SeeedSensecapSolar,
        Wipe,
        "seeed_sensecap_solar_wipe",
        &[Feature::Qspi],
        XIAO_BASE,
        48,
    ),
    img(HeltecT114, Wipe, "heltec_t114_wipe", &[], S140V6_BASE, 48),
    img(
        SeeedWioTrackerL1,
        Wipe,
        "seeed_wio_tracker_l1_wipe",
        &[Feature::Qspi],
        XIAO_BASE,
        48,
    ),
    img(
        RakWismeshTag,
        Wipe,
        "rak_wismesh_tag_wipe",
        &[],
        S140V6_BASE,
        48,
    ),
    img(
        ElecrowThinkNodeM3,
        Wipe,
        "elecrow_thinknode_m3_wipe",
        &[],
        S140V6_BASE,
        48,
    ),
    img(
        ElecrowThinkNodeM1,
        Wipe,
        "elecrow_thinknode_m1_wipe",
        &[Feature::Qspi],
        S140V6_BASE,
        48,
    ),
    img(
        LilygoTechoLite,
        Wipe,
        "lilygo_techo_lite_wipe",
        &[],
        S140V6_BASE,
        48,
    ),
    img(
        Techo,
        Wipe,
        "lilygo_techo_wipe",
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
    // The AB Labs XIAO LR2021 carrier (XIAO nRF54L15): built, never released (unreleased status) until the
    // hardware tests and a 24 h soak pass. Size targets are the role targets, as
    // the xiao54's; the first builds measured 381 KiB (companion) and 231 KiB (repeater), about
    // 7 KiB below the xiao54's.
    img(
        Xiao54Lr2021,
        Companion,
        "ablabs_xiao_nrf54l15_lr2021_companion",
        &[Feature::Lr2021],
        0,
        560,
    ),
    img(
        Xiao54Lr2021,
        Repeater,
        "ablabs_xiao_nrf54l15_lr2021_repeater",
        &[Feature::Lr2021],
        0,
        450,
    ),
    img(
        Xiao54Lr2021,
        Bringup,
        "bringup_nrf54_lr2021",
        &[Feature::Lr2021],
        0,
        0,
    ),
    // ESP32-S3, built in `fw-esp` (base 0x10000, the `ota_0` partition).
    img(
        XiaoEsp32s3,
        Companion,
        "xiao_esp32s3_companion",
        &[Feature::Ota, Feature::CompanionWifi],
        ESP_BASE,
        ESP_COMPANION_TARGET,
    ),
    img(
        XiaoEsp32s3,
        Repeater,
        "xiao_esp32s3_repeater",
        &[Feature::Ota, Feature::LightSleep],
        ESP_BASE,
        ESP_OTA_SLEEP_TARGET,
    ),
    img(
        XiaoEsp32s3,
        RoomServer,
        "xiao_esp32s3_room_server",
        &[Feature::Ota, Feature::LightSleep],
        ESP_BASE,
        ESP_OTA_SLEEP_TARGET,
    ),
    img(
        XiaoEsp32s3,
        Sensor,
        "xiao_esp32s3_sensor",
        &[Feature::LightSleep],
        ESP_BASE,
        ESP_SENSOR_SLEEP_TARGET,
    ),
    img(
        XiaoEsp32s3,
        Kiss,
        "xiao_esp32s3_kiss",
        &[],
        ESP_BASE,
        ESP_TARGET,
    ),
    img(
        XiaoEsp32s3,
        Observer,
        "xiao_esp32s3_observer",
        &[Feature::Wifi],
        ESP_BASE,
        ESP_OBSERVER_TARGET,
    ),
    img(
        XiaoEsp32s3,
        RepeaterUplink,
        "xiao_esp32s3_repeater_uplink",
        &[Feature::Wifi],
        ESP_BASE,
        ESP_UPLINK_TARGET,
    ),
    img(
        XiaoEsp32s3,
        RoomServerUplink,
        "xiao_esp32s3_room_server_uplink",
        &[Feature::Wifi],
        ESP_BASE,
        ESP_UPLINK_TARGET,
    ),
    img(
        XiaoEsp32s3,
        RepeaterBridgeRs232,
        "xiao_esp32s3_repeater_bridge_rs232",
        &[Feature::Ota, Feature::Rs232Bridge],
        ESP_BASE,
        ESP_BRIDGE_RS232_TARGET,
    ),
    img(
        XiaoEsp32s3,
        RepeaterBridgeEspnow,
        "xiao_esp32s3_repeater_bridge_espnow",
        &[Feature::EspnowBridge],
        ESP_BASE,
        ESP_BRIDGE_ESPNOW_TARGET,
    ),
    // The RAK3112 companion (BLE, with the XIAO's companion WiFi): the same features and target as
    // the XIAO ESP32-S3 companion; released, marked untested, like every RAK3112 image.
    img(
        Rak3112,
        Companion,
        "rak3112_companion",
        &[Feature::Ota, Feature::CompanionWifi],
        ESP_BASE,
        ESP_COMPANION_TARGET,
    ),
    img(
        Rak3112,
        Repeater,
        "rak3112_repeater",
        &[Feature::Ota, Feature::LightSleep],
        ESP_BASE,
        ESP_OTA_SLEEP_TARGET,
    ),
    img(
        Rak3112,
        RoomServer,
        "rak3112_room_server",
        &[Feature::Ota, Feature::LightSleep],
        ESP_BASE,
        ESP_OTA_SLEEP_TARGET,
    ),
    img(
        Rak3112,
        Sensor,
        "rak3112_sensor",
        &[Feature::LightSleep],
        ESP_BASE,
        ESP_SENSOR_SLEEP_TARGET,
    ),
    img(Rak3112, Kiss, "rak3112_kiss", &[], ESP_BASE, ESP_TARGET),
    img(
        Rak3112,
        Observer,
        "rak3112_observer",
        &[Feature::Wifi],
        ESP_BASE,
        ESP_OBSERVER_TARGET,
    ),
    img(
        Rak3112,
        RepeaterUplink,
        "rak3112_repeater_uplink",
        &[Feature::Wifi],
        ESP_BASE,
        ESP_UPLINK_TARGET,
    ),
    img(
        Rak3112,
        RoomServerUplink,
        "rak3112_room_server_uplink",
        &[Feature::Wifi],
        ESP_BASE,
        ESP_UPLINK_TARGET,
    ),
    img(
        Rak3112,
        RepeaterBridgeRs232,
        "rak3112_repeater_bridge_rs232",
        &[Feature::Ota, Feature::Rs232Bridge],
        ESP_BASE,
        ESP_BRIDGE_RS232_TARGET,
    ),
    img(
        Rak3112,
        RepeaterBridgeEspnow,
        "rak3112_repeater_bridge_espnow",
        &[Feature::EspnowBridge],
        ESP_BASE,
        ESP_BRIDGE_ESPNOW_TARGET,
    ),
    // The Heltec WiFi LoRa 32 boards: the six node images each, released and marked untested.
    // The V4-R8 has the 8 MB PSRAM the companion's WiFi needs; the V3 (no PSRAM) and the V4 (2 MB
    // quad) do not, so their companions are BLE and the OTA hotspot only. No light sleep, uplink
    // or bridge images.
    img(
        HeltecV3,
        Companion,
        "heltec_v3_companion",
        &[Feature::Ota],
        ESP_BASE,
        HELTEC_V3_COMPANION_TARGET,
    ),
    img(
        HeltecV3,
        Repeater,
        "heltec_v3_repeater",
        &[Feature::Ota],
        ESP_BASE,
        HELTEC_V3_OTA_TARGET,
    ),
    img(
        HeltecV3,
        RoomServer,
        "heltec_v3_room_server",
        &[Feature::Ota],
        ESP_BASE,
        HELTEC_V3_OTA_TARGET,
    ),
    img(
        HeltecV3,
        Sensor,
        "heltec_v3_sensor",
        &[],
        ESP_BASE,
        HELTEC_V3_TARGET,
    ),
    img(
        HeltecV3,
        Kiss,
        "heltec_v3_kiss",
        &[],
        ESP_BASE,
        HELTEC_V3_TARGET,
    ),
    img(
        HeltecV3,
        Observer,
        "heltec_v3_observer",
        &[Feature::Wifi],
        ESP_BASE,
        HELTEC_V3_OBSERVER_TARGET,
    ),
    img(
        HeltecV4,
        Companion,
        "heltec_v4_companion",
        &[Feature::Ota],
        ESP_BASE,
        HELTEC_V4_COMPANION_TARGET,
    ),
    img(
        HeltecV4,
        Repeater,
        "heltec_v4_repeater",
        &[Feature::Ota],
        ESP_BASE,
        HELTEC_V4_OTA_TARGET,
    ),
    img(
        HeltecV4,
        RoomServer,
        "heltec_v4_room_server",
        &[Feature::Ota],
        ESP_BASE,
        HELTEC_V4_OTA_TARGET,
    ),
    img(
        HeltecV4,
        Sensor,
        "heltec_v4_sensor",
        &[],
        ESP_BASE,
        HELTEC_V4_TARGET,
    ),
    img(
        HeltecV4,
        Kiss,
        "heltec_v4_kiss",
        &[],
        ESP_BASE,
        HELTEC_V4_TARGET,
    ),
    img(
        HeltecV4,
        Observer,
        "heltec_v4_observer",
        &[Feature::Wifi],
        ESP_BASE,
        HELTEC_V4_OBSERVER_TARGET,
    ),
    img(
        HeltecV4R8,
        Companion,
        "heltec_v4r8_companion",
        &[Feature::Ota, Feature::CompanionWifi],
        ESP_BASE,
        HELTEC_V4R8_COMPANION_TARGET,
    ),
    img(
        HeltecV4R8,
        Repeater,
        "heltec_v4r8_repeater",
        &[Feature::Ota],
        ESP_BASE,
        HELTEC_V4_OTA_TARGET,
    ),
    img(
        HeltecV4R8,
        RoomServer,
        "heltec_v4r8_room_server",
        &[Feature::Ota],
        ESP_BASE,
        HELTEC_V4_OTA_TARGET,
    ),
    img(
        HeltecV4R8,
        Sensor,
        "heltec_v4r8_sensor",
        &[],
        ESP_BASE,
        HELTEC_V4_TARGET,
    ),
    img(
        HeltecV4R8,
        Kiss,
        "heltec_v4r8_kiss",
        &[],
        ESP_BASE,
        HELTEC_V4_TARGET,
    ),
    img(
        HeltecV4R8,
        Observer,
        "heltec_v4r8_observer",
        &[Feature::Wifi],
        ESP_BASE,
        HELTEC_V4_OBSERVER_TARGET,
    ),
    // The LilyGo T-Beam 1W: the RAK3112's image set (the companion with BLE and its WiFi, light
    // sleep on the repeater, room server and sensor, the observer, uplink and bridge images);
    // released (tested on hardware as a companion). Its own targets: the board adds the PA fan task,
    // the thermistor's ADC2 reading and the battery reading to the RAK3112's images.
    img(
        LilygoTbeam1w,
        Companion,
        "lilygo_tbeam_1w_companion",
        &[Feature::PaFan, Feature::Ota, Feature::CompanionWifi],
        ESP_BASE,
        TBEAM_1W_COMPANION_TARGET,
    ),
    img(
        LilygoTbeam1w,
        Repeater,
        "lilygo_tbeam_1w_repeater",
        &[Feature::PaFan, Feature::Ota, Feature::LightSleep],
        ESP_BASE,
        TBEAM_1W_OTA_SLEEP_TARGET,
    ),
    img(
        LilygoTbeam1w,
        RoomServer,
        "lilygo_tbeam_1w_room_server",
        &[Feature::PaFan, Feature::Ota, Feature::LightSleep],
        ESP_BASE,
        TBEAM_1W_OTA_SLEEP_TARGET,
    ),
    img(
        LilygoTbeam1w,
        Sensor,
        "lilygo_tbeam_1w_sensor",
        &[Feature::PaFan, Feature::LightSleep],
        ESP_BASE,
        TBEAM_1W_SENSOR_SLEEP_TARGET,
    ),
    img(
        LilygoTbeam1w,
        Kiss,
        "lilygo_tbeam_1w_kiss",
        &[Feature::PaFan],
        ESP_BASE,
        TBEAM_1W_TARGET,
    ),
    img(
        LilygoTbeam1w,
        Observer,
        "lilygo_tbeam_1w_observer",
        &[Feature::PaFan, Feature::Wifi],
        ESP_BASE,
        TBEAM_1W_OBSERVER_TARGET,
    ),
    img(
        LilygoTbeam1w,
        RepeaterUplink,
        "lilygo_tbeam_1w_repeater_uplink",
        &[Feature::PaFan, Feature::Wifi],
        ESP_BASE,
        TBEAM_1W_UPLINK_TARGET,
    ),
    img(
        LilygoTbeam1w,
        RoomServerUplink,
        "lilygo_tbeam_1w_room_server_uplink",
        &[Feature::PaFan, Feature::Wifi],
        ESP_BASE,
        TBEAM_1W_UPLINK_TARGET,
    ),
    img(
        LilygoTbeam1w,
        RepeaterBridgeRs232,
        "lilygo_tbeam_1w_repeater_bridge_rs232",
        &[Feature::PaFan, Feature::Ota, Feature::Rs232Bridge],
        ESP_BASE,
        TBEAM_1W_BRIDGE_RS232_TARGET,
    ),
    img(
        LilygoTbeam1w,
        RepeaterBridgeEspnow,
        "lilygo_tbeam_1w_repeater_bridge_espnow",
        &[Feature::PaFan, Feature::EspnowBridge],
        ESP_BASE,
        TBEAM_1W_BRIDGE_ESPNOW_TARGET,
    ),
    // The B&Q Station G2: the T-Beam 1W's image set without the fan and the RS-232 bridge;
    // released, marked untested.
    img(
        StationG2,
        Companion,
        "station_g2_companion",
        &[Feature::ExternalPa, Feature::Ota, Feature::CompanionWifi],
        ESP_BASE,
        STATION_G2_COMPANION_TARGET,
    ),
    img(
        StationG2,
        Repeater,
        "station_g2_repeater",
        &[Feature::ExternalPa, Feature::Ota, Feature::LightSleep],
        ESP_BASE,
        STATION_G2_OTA_SLEEP_TARGET,
    ),
    img(
        StationG2,
        RoomServer,
        "station_g2_room_server",
        &[Feature::ExternalPa, Feature::Ota, Feature::LightSleep],
        ESP_BASE,
        STATION_G2_OTA_SLEEP_TARGET,
    ),
    img(
        StationG2,
        Sensor,
        "station_g2_sensor",
        &[Feature::ExternalPa, Feature::LightSleep],
        ESP_BASE,
        STATION_G2_SENSOR_SLEEP_TARGET,
    ),
    img(
        StationG2,
        Kiss,
        "station_g2_kiss",
        &[Feature::ExternalPa],
        ESP_BASE,
        STATION_G2_TARGET,
    ),
    img(
        StationG2,
        Observer,
        "station_g2_observer",
        &[Feature::ExternalPa, Feature::Wifi],
        ESP_BASE,
        STATION_G2_OBSERVER_TARGET,
    ),
    img(
        StationG2,
        RepeaterUplink,
        "station_g2_repeater_uplink",
        &[Feature::ExternalPa, Feature::Wifi],
        ESP_BASE,
        STATION_G2_UPLINK_TARGET,
    ),
    img(
        StationG2,
        RoomServerUplink,
        "station_g2_room_server_uplink",
        &[Feature::ExternalPa, Feature::Wifi],
        ESP_BASE,
        STATION_G2_UPLINK_TARGET,
    ),
    img(
        StationG2,
        RepeaterBridgeEspnow,
        "station_g2_repeater_bridge_espnow",
        &[Feature::ExternalPa, Feature::EspnowBridge],
        ESP_BASE,
        STATION_G2_BRIDGE_ESPNOW_TARGET,
    ),
    // The LilyGo T-Beam Supreme: six images, light sleep on the repeater, room server and sensor.
    // The firmware does not use its external PSRAM, so there is no companion WiFi and no uplink
    // image. Released, marked untested.
    img(
        LilygoTbeamSupreme,
        Companion,
        "lilygo_tbeam_supreme_companion",
        &[Feature::Axp2101, Feature::Ota],
        ESP_BASE,
        TBEAM_SUPREME_COMPANION_TARGET,
    ),
    img(
        LilygoTbeamSupreme,
        Repeater,
        "lilygo_tbeam_supreme_repeater",
        &[Feature::Axp2101, Feature::Ota, Feature::LightSleep],
        ESP_BASE,
        TBEAM_SUPREME_OTA_SLEEP_TARGET,
    ),
    img(
        LilygoTbeamSupreme,
        RoomServer,
        "lilygo_tbeam_supreme_room_server",
        &[Feature::Axp2101, Feature::Ota, Feature::LightSleep],
        ESP_BASE,
        TBEAM_SUPREME_OTA_SLEEP_TARGET,
    ),
    img(
        LilygoTbeamSupreme,
        Sensor,
        "lilygo_tbeam_supreme_sensor",
        &[Feature::Axp2101, Feature::LightSleep],
        ESP_BASE,
        TBEAM_SUPREME_SENSOR_SLEEP_TARGET,
    ),
    img(
        LilygoTbeamSupreme,
        Kiss,
        "lilygo_tbeam_supreme_kiss",
        &[Feature::Axp2101],
        ESP_BASE,
        TBEAM_SUPREME_TARGET,
    ),
    img(
        LilygoTbeamSupreme,
        Observer,
        "lilygo_tbeam_supreme_observer",
        &[Feature::Axp2101, Feature::Wifi],
        ESP_BASE,
        TBEAM_SUPREME_OBSERVER_TARGET,
    ),
    // The T-Deck: the companion only, with the display; released.
    img(
        LilygoTdeck,
        Companion,
        "lilygo_tdeck_companion",
        &[Feature::TdeckUi, Feature::HandheldOta, Feature::LuaApps],
        ESP_BASE,
        ESP_TDECK_TARGET,
    ),
    // Bench only: the T-Deck companion with the UI under continuous full redraws, for the
    // shared-bus contention test (`cargo xtask build lilygo-tdeck bringup`). Debug-only: never
    // in `build all`, a release or a signed image (`ui-stress` includes `dev-stats`).
    img(
        LilygoTdeck,
        Bringup,
        "lilygo_tdeck_ui_stress",
        &[Feature::UiStress],
        ESP_BASE,
        0,
    ),
];

impl Image {
    /// Image size in bytes above which the build fails: the board's own limit where it has one
    /// ([`Board::fail_bytes`]), else the chip's ([`Chip::fail_bytes`]).
    pub const fn fail_bytes(&self) -> u32 {
        match self.board.fail_bytes() {
            Some(b) => b,
            None => self.chip.fail_bytes(),
        }
    }
}

/// Finds the image for a board and role.
pub fn find(board: Board, role: Role) -> Option<&'static Image> {
    IMAGES.iter().find(|i| i.board == board && i.role == role)
}

impl Image {
    /// True for nRF54 debug-only images: they exist only as the `-dev` variant.
    pub fn dev_only(&self) -> bool {
        self.chip == Chip::Nrf54l15 && !self.shipped
    }

    /// The main stack (KiB) of the release or the `-dev` image; a build with another size fails
    /// (`image::stack_ok`).
    ///
    /// On the ESP32-S3 the stack is what the statics leave, so this is the least it may be. All
    /// mesh work runs on it, interrupts included. A companion takes 28 to 30 KB (checking and
    /// saving the heard adverts) and an interrupt up to 4 KB more; the other roles stay under
    /// 26 KB with one, and the smallest of their stacks is 35.7 KB (an uplink image).
    ///
    /// On the nRF chips it is the exact size of the block `fw-nrf/memory_x.rs` reserves. The deepest
    /// path of a companion takes 23.5 KB (nRF54L15) to 24.9 KB (nRF52840), and the radio's
    /// interrupt 3 to 3.6 KB more; the other roles stay under 18 KB with one. The nRF54L15 has no
    /// RAM for 32 KiB, and the `-dev` companion, which also holds the RTT buffer, none for 27 KiB.
    /// Its lowest 1 KiB is the guard (`mpu_guard.rs`), so 26 KiB can be used. That holds every
    /// path with an interrupt but one: `set prv.key` typed in the app is about 0.4 KB short if the
    /// radio's deepest interrupt comes at its deepest point. The guard then restarts the node
    /// before the new key is saved.
    pub const fn stack_kib(&self, dev: bool) -> u32 {
        match (self.chip, self.role) {
            (Chip::Esp32s3, Role::Companion) => 40,
            (Chip::Esp32s3, _) => 32,
            (Chip::Nrf52840, Role::Companion) => 32,
            (Chip::Nrf54l15, Role::Companion) if dev => 25,
            (Chip::Nrf54l15, Role::Companion) => 27,
            (Chip::Nrf52840 | Chip::Nrf54l15, _) => 24,
        }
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

    /// `sd-bench` (every T-Deck backup passphrase in the log) comes only through `ui-stress`, and
    /// only on the debug-only T-Deck bench row: never in `build all`, a release or a signed
    /// image. (fw-esp also refuses to compile `sd-bench` without `ui-stress`.)
    #[test]
    fn sd_bench_is_only_in_the_bench_row() {
        for i in IMAGES {
            for f in i.features {
                assert_ne!(
                    f.name(),
                    "sd-bench",
                    "{}: never a feature of its own",
                    i.bin
                );
            }
            if i.features.contains(&Feature::UiStress) {
                assert_eq!(
                    (i.board, i.role),
                    (Board::LilygoTdeck, Role::Bringup),
                    "{}",
                    i.bin
                );
                assert!(!i.shipped && !i.release, "{}", i.bin);
            }
        }
        assert_eq!(
            IMAGES
                .iter()
                .filter(|i| i.features.contains(&Feature::UiStress))
                .count(),
            1
        );
    }

    #[test]
    fn counts_match_the_shipped_set() {
        let count = |chip| {
            IMAGES
                .iter()
                .filter(|i| i.chip == chip && i.shipped)
                .count()
        };
        assert_eq!(
            (
                count(Chip::Nrf52840),
                count(Chip::Nrf54l15),
                count(Chip::Esp32s3)
            ),
            (66, 7, 64)
        );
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
                Board::Xiao
                | Board::SeeedT1000e
                | Board::SeeedSensecapSolar
                | Board::SeeedWioTrackerL1 => 0x27000,
                Board::Xiao54 | Board::Xiao54Lr2021 => 0,
                Board::XiaoEsp32s3
                | Board::Rak3112
                | Board::LilygoTdeck
                | Board::HeltecV3
                | Board::HeltecV4
                | Board::HeltecV4R8
                | Board::LilygoTbeam1w
                | Board::StationG2
                | Board::LilygoTbeamSupreme => 0x10000,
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
                Board::Xiao54Lr2021 => "ablabs_xiao_nrf54l15_lr2021",
                Board::XiaoEsp32s3 => "xiao_esp32s3",
                Board::Rak3112 => "rak3112",
                Board::Rak4631 => "rak4631",
                Board::LilygoTdeck => "lilygo_tdeck",
                Board::HeltecT096 => "heltec_t096",
                Board::HeltecV3 => "heltec_v3",
                Board::HeltecV4 => "heltec_v4",
                Board::HeltecV4R8 => "heltec_v4r8",
                Board::SeeedT1000e => "seeed_t1000e",
                Board::LilygoTbeam1w => "lilygo_tbeam_1w",
                Board::SeeedSensecapSolar => "seeed_sensecap_solar",
                Board::HeltecT114 => "heltec_t114",
                Board::SeeedWioTrackerL1 => "seeed_wio_tracker_l1",
                Board::RakWismeshTag => "rak_wismesh_tag",
                Board::StationG2 => "station_g2",
                Board::LilygoTbeamSupreme => "lilygo_tbeam_supreme",
                Board::ElecrowThinkNodeM3 => "elecrow_thinknode_m3",
                Board::ElecrowThinkNodeM1 => "elecrow_thinknode_m1",
                Board::LilygoTechoLite => "lilygo_techo_lite",
            };
            let want = format!("{prefix}_{}", i.role.name().replace('-', "_"));
            assert_eq!(i.bin, want);
        }
    }

    #[test]
    fn rak4631_rows_are_released() {
        let want = [
            (Role::Companion, "rak4631_companion", 560, true),
            (Role::Repeater, "rak4631_repeater", 450, true),
            (Role::RoomServer, "rak4631_room_server", 360, true),
            (Role::Sensor, "rak4631_sensor", 360, true),
            (Role::Kiss, "rak4631_kiss", 240, true),
            (Role::Maint, "rak4631_maint", 48, false),
            (Role::Wipe, "rak4631_wipe", 48, false),
        ];
        let rows: Vec<_> = IMAGES
            .iter()
            .filter(|i| i.board == Board::Rak4631)
            .collect();
        assert_eq!(rows.len(), want.len());
        for (role, bin, kib, sensors) in want {
            let i = find(Board::Rak4631, role).unwrap();
            assert_eq!((i.bin, i.target_kib, i.base), (bin, kib, 0x26000));
            assert_eq!(i.chip, Chip::Nrf52840);
            assert_eq!(i.release, sensors, "{bin}");
            assert_eq!(i.shipped, sensors, "{bin}");
            // `env-sensors` on the node images, nothing on the tool images.
            let feats: &[Feature] = if sensors { &[Feature::EnvSensors] } else { &[] };
            assert_eq!(i.features, feats, "{bin}");
        }
        assert_eq!(Feature::EnvSensors.name(), "env-sensors");
        assert_eq!(Board::Rak4631.status(), BoardStatus::Released);
        assert_eq!(Board::Rak4631.sd_fwid(), Board::Rak3401.sd_fwid());
        assert_eq!(Board::Rak4631.sd_fwid(), Some(0x00B6));
        assert!(!Board::Rak4631.requires_probe_serial());
        // The env-sensors feature is on no board's images but these two.
        for i in IMAGES
            .iter()
            .filter(|i| !matches!(i.board, Board::Rak4631 | Board::SeeedWioTrackerL1))
        {
            assert!(!i.features.contains(&Feature::EnvSensors), "{}", i.bin);
        }
    }

    #[test]
    fn wio_tracker_l1_and_wismesh_tag_rows_are_released_as_untested() {
        let l1: &[Feature] = &[Feature::Qspi, Feature::Gps, Feature::EnvSensors];
        let l1_kiss: &[Feature] = &[Feature::Qspi, Feature::EnvSensors];
        let qspi: &[Feature] = &[Feature::Qspi];
        let gps: &[Feature] = &[Feature::Gps];
        type Want = [(Role, &'static str, u32, &'static [Feature]); 7];
        let boards: [(Board, u32, u16, Want); 2] = [
            (
                Board::SeeedWioTrackerL1,
                0x27000,
                0x0123,
                [
                    (Role::Companion, "seeed_wio_tracker_l1_companion", 560, l1),
                    (Role::Repeater, "seeed_wio_tracker_l1_repeater", 450, l1),
                    (
                        Role::RoomServer,
                        "seeed_wio_tracker_l1_room_server",
                        360,
                        l1,
                    ),
                    (Role::Sensor, "seeed_wio_tracker_l1_sensor", 360, l1),
                    (Role::Kiss, "seeed_wio_tracker_l1_kiss", 240, l1_kiss),
                    (Role::Maint, "seeed_wio_tracker_l1_maint", 48, qspi),
                    (Role::Wipe, "seeed_wio_tracker_l1_wipe", 48, qspi),
                ],
            ),
            (
                Board::RakWismeshTag,
                0x26000,
                0x00B6,
                [
                    (Role::Companion, "rak_wismesh_tag_companion", 560, gps),
                    (Role::Repeater, "rak_wismesh_tag_repeater", 450, gps),
                    (Role::RoomServer, "rak_wismesh_tag_room_server", 360, gps),
                    (Role::Sensor, "rak_wismesh_tag_sensor", 360, gps),
                    (Role::Kiss, "rak_wismesh_tag_kiss", 240, &[]),
                    (Role::Maint, "rak_wismesh_tag_maint", 48, &[]),
                    (Role::Wipe, "rak_wismesh_tag_wipe", 48, &[]),
                ],
            ),
        ];
        for (board, base, fwid, want) in boards {
            let rows = IMAGES.iter().filter(|i| i.board == board).count();
            assert_eq!(rows, want.len(), "{board}");
            for (role, bin, kib, features) in want {
                let i = find(board, role).unwrap();
                assert_eq!((i.bin, i.target_kib, i.base), (bin, kib, base));
                assert_eq!(i.features, features, "{bin}");
                let node = !role.is_tool();
                assert_eq!((i.shipped, i.release), (node, node), "{bin}");
            }
            assert_eq!(board.status(), BoardStatus::Untested);
            assert_eq!(board.sd_fwid(), Some(fwid));
            assert_eq!(board.chip(), Chip::Nrf52840);
            assert!(!board.requires_probe_serial());
        }
        for near in [
            "wio",
            "l1",
            "wio-l1-1w",
            "tag",
            "wismesh",
            "rak_wismesh_tag",
        ] {
            assert_eq!(Board::parse(near), None, "{near}");
        }
    }

    #[test]
    fn thinknode_m3_rows_are_released_as_untested() {
        let both: &[Feature] = &[Feature::Lr1110, Feature::Gps];
        let radio: &[Feature] = &[Feature::Lr1110];
        let board = Board::ElecrowThinkNodeM3;
        let want: [(Role, &str, u32, &[Feature]); 7] = [
            (Role::Companion, "elecrow_thinknode_m3_companion", 560, both),
            (Role::Repeater, "elecrow_thinknode_m3_repeater", 450, both),
            (
                Role::RoomServer,
                "elecrow_thinknode_m3_room_server",
                360,
                both,
            ),
            (Role::Sensor, "elecrow_thinknode_m3_sensor", 360, both),
            (Role::Kiss, "elecrow_thinknode_m3_kiss", 240, radio),
            (Role::Maint, "elecrow_thinknode_m3_maint", 48, &[]),
            (Role::Wipe, "elecrow_thinknode_m3_wipe", 48, &[]),
        ];
        assert_eq!(
            IMAGES.iter().filter(|i| i.board == board).count(),
            want.len()
        );
        for (role, bin, kib, features) in want {
            let i = find(board, role).unwrap();
            assert_eq!((i.bin, i.target_kib, i.base), (bin, kib, 0x26000));
            assert_eq!(i.features, features, "{bin}");
            let node = !role.is_tool();
            assert_eq!((i.shipped, i.release), (node, node), "{bin}");
        }
        assert_eq!(board.status(), BoardStatus::Untested);
        assert_eq!(board.sd_fwid(), Some(0x00B6));
        assert_eq!(board.chip(), Chip::Nrf52840);
        assert!(!board.requires_probe_serial());
        for near in ["thinknode", "thinknode-m3", "M3", "elecrow_thinknode_m3"] {
            assert_eq!(Board::parse(near), None, "{near}");
        }
    }

    /// The ThinkNode M1's rows are the T-Echo's; the T-Echo Lite's have the smaller screen and no
    /// external flash.
    #[test]
    fn thinknode_m1_and_techo_lite_rows_follow_the_techo() {
        for (board, bin) in [
            (Board::ElecrowThinkNodeM1, "elecrow_thinknode_m1"),
            (Board::LilygoTechoLite, "lilygo_techo_lite"),
        ] {
            assert_eq!(IMAGES.iter().filter(|i| i.board == board).count(), 7);
            for t in IMAGES.iter().filter(|i| i.board == Board::Techo) {
                let i = find(board, t.role).unwrap();
                assert_eq!(i.bin, t.bin.replace("lilygo_techo", bin));
                assert_eq!((i.base, i.target_kib), (t.base, t.target_kib), "{bin}");
                assert_eq!((i.shipped, i.release), (t.shipped, t.release), "{bin}");
                let mut want: HashSet<Feature> = t.features.iter().copied().collect();
                if board == Board::LilygoTechoLite {
                    want.remove(&Feature::Qspi);
                    if want.contains(&Feature::Epd) {
                        want.insert(Feature::Epd192x176);
                    }
                }
                let got: HashSet<Feature> = i.features.iter().copied().collect();
                assert_eq!(got, want, "{}", i.bin);
            }
            assert_eq!(board.status(), BoardStatus::Untested);
            assert_eq!(board.sd_fwid(), Some(0x00B6));
            assert_eq!(board.chip(), Chip::Nrf52840);
            assert!(!board.requires_probe_serial());
        }
        for near in ["thinknode-m1", "M1", "lite", "techo_lite", "t-echo-lite"] {
            assert_eq!(Board::parse(near), None, "{near}");
        }
    }

    #[test]
    fn heltec_t096_rows_are_released_as_the_t1s() {
        let gps: &[Feature] = &[Feature::Gps];
        let want: [(Role, &str, u32, &[Feature]); 7] = [
            (
                Role::Companion,
                "heltec_t096_companion",
                600,
                &[Feature::Display, Feature::Gps],
            ),
            (Role::Repeater, "heltec_t096_repeater", 450, gps),
            (Role::RoomServer, "heltec_t096_room_server", 360, gps),
            (Role::Sensor, "heltec_t096_sensor", 360, gps),
            (Role::Kiss, "heltec_t096_kiss", 240, &[]),
            (Role::Maint, "heltec_t096_maint", 48, &[]),
            (Role::Wipe, "heltec_t096_wipe", 48, &[]),
        ];
        let rows = IMAGES
            .iter()
            .filter(|i| i.board == Board::HeltecT096)
            .count();
        assert_eq!(rows, want.len());
        for (role, bin, kib, feats) in want {
            let i = find(Board::HeltecT096, role).unwrap();
            assert_eq!((i.bin, i.target_kib, i.base), (bin, kib, 0x26000));
            assert_eq!(i.chip, Chip::Nrf52840);
            // Node images released, tool images (maint, wipe) in the tools bundle only.
            assert_eq!(i.release, !role.is_tool(), "{bin}");
            assert_eq!(i.shipped, !role.is_tool(), "{bin}");
            assert_eq!(i.features, feats, "{bin}");
            // The same features, size target and release status as the T1's image of the role.
            let t1 = find(Board::HeltecT1, role).unwrap();
            assert_eq!(
                (i.features, i.target_kib, i.release, i.shipped),
                (t1.features, t1.target_kib, t1.release, t1.shipped)
            );
        }
        // The T1's SoftDevice, so the T1's legacy DFU packages and app base.
        assert_eq!(Board::HeltecT096.sd_fwid(), Board::HeltecT1.sd_fwid());
        assert_eq!(Board::HeltecT096.sd_fwid(), Some(0x00B6));
        assert!(!Board::HeltecT096.requires_probe_serial());
        assert_eq!(Board::parse("heltec-t096"), Some(Board::HeltecT096));
        assert_eq!(Board::parse("t096"), Some(Board::HeltecT096));
        assert_eq!(Board::parse("t1"), Some(Board::HeltecT1));
        for near in ["t96", "t0", "heltec-t96", "heltec_t096", "T096"] {
            assert_eq!(Board::parse(near), None, "{near}");
        }
    }

    #[test]
    fn seeed_t1000e_node_rows_are_released() {
        let want = [
            (Role::Companion, "seeed_t1000e_companion", 560, true),
            (Role::Repeater, "seeed_t1000e_repeater", 450, true),
            (Role::Maint, "seeed_t1000e_maint", 48, false),
            (Role::Wipe, "seeed_t1000e_wipe", 48, false),
            (Role::Bringup, "bringup_t1000e", 0, false),
        ];
        let rows = IMAGES
            .iter()
            .filter(|i| i.board == Board::SeeedT1000e)
            .count();
        assert_eq!(rows, want.len());
        for (role, bin, kib, node) in want {
            let i = find(Board::SeeedT1000e, role).unwrap();
            assert_eq!((i.bin, i.target_kib, i.base), (bin, kib, 0x27000));
            assert_eq!(i.chip, Chip::Nrf52840);
            // The node images are released; the tools and the bring-up never.
            assert_eq!(i.release, node, "{bin}");
            assert_eq!(i.shipped, node, "{bin}");
            let feats: &[Feature] = if node || role == Role::Bringup {
                &[Feature::Lr1110, Feature::Gps]
            } else {
                &[]
            };
            assert_eq!(i.features, feats, "{bin}");
        }
        assert_eq!(Feature::Lr1110.name(), "lr1110");
        assert_eq!(Board::SeeedT1000e.status(), BoardStatus::Released);
        assert_eq!(Board::SeeedT1000e.title(), "Seeed T1000-E");
        // The XIAO's SoftDevice (S140 7.3.0) and app base, so its legacy DFU packages.
        assert_eq!(Board::SeeedT1000e.sd_fwid(), Some(0x0123));
        assert_eq!(Board::SeeedT1000e.sd_fwid(), Board::Xiao.sd_fwid());
        assert!(!Board::SeeedT1000e.requires_probe_serial());
        assert_eq!(Board::parse("seeed-t1000e"), Some(Board::SeeedT1000e));
        assert_eq!(Board::parse("t1000e"), Some(Board::SeeedT1000e));
        assert_eq!(Board::parse("xiao"), Some(Board::Xiao));
        for near in ["t1000", "seeed", "t1000-e", "seeed_t1000e", "T1000E"] {
            assert_eq!(Board::parse(near), None, "{near}");
        }
        // The LR1110 driver is on the T1000-E's and the ThinkNode M3's images only.
        for i in IMAGES
            .iter()
            .filter(|i| !matches!(i.board, Board::SeeedT1000e | Board::ElecrowThinkNodeM3))
        {
            assert!(!i.features.contains(&Feature::Lr1110), "{}", i.bin);
        }
    }

    #[test]
    fn seeed_sensecap_solar_rows_are_released_as_untested() {
        let qspi_gps: &[Feature] = &[Feature::Qspi, Feature::Gps];
        let qspi: &[Feature] = &[Feature::Qspi];
        let want: [(Role, &str, u32, &[Feature]); 7] = [
            (
                Role::Companion,
                "seeed_sensecap_solar_companion",
                560,
                qspi_gps,
            ),
            (
                Role::Repeater,
                "seeed_sensecap_solar_repeater",
                450,
                qspi_gps,
            ),
            (
                Role::RoomServer,
                "seeed_sensecap_solar_room_server",
                360,
                qspi_gps,
            ),
            (Role::Sensor, "seeed_sensecap_solar_sensor", 360, qspi_gps),
            (Role::Kiss, "seeed_sensecap_solar_kiss", 240, qspi),
            (Role::Maint, "seeed_sensecap_solar_maint", 48, qspi),
            (Role::Wipe, "seeed_sensecap_solar_wipe", 48, qspi),
        ];
        let rows = IMAGES
            .iter()
            .filter(|i| i.board == Board::SeeedSensecapSolar)
            .count();
        assert_eq!(rows, want.len());
        for (role, bin, kib, feats) in want {
            let i = find(Board::SeeedSensecapSolar, role).unwrap();
            assert_eq!((i.bin, i.target_kib, i.base), (bin, kib, 0x27000));
            assert_eq!(i.chip, Chip::Nrf52840);
            // Node images released (marked untested), tool images in the tools bundle only.
            assert_eq!(i.release, !role.is_tool(), "{bin}");
            assert_eq!(i.shipped, !role.is_tool(), "{bin}");
            assert_eq!(i.features, feats, "{bin}");
        }
        assert_eq!(Board::SeeedSensecapSolar.status(), BoardStatus::Untested);
        assert_eq!(
            Board::SeeedSensecapSolar.title(),
            "Seeed SenseCAP Solar Node P1"
        );
        // The XIAO's SoftDevice (S140 7.3.0) and app base, so its legacy DFU packages.
        assert_eq!(Board::SeeedSensecapSolar.sd_fwid(), Some(0x0123));
        assert_eq!(Board::SeeedSensecapSolar.sd_fwid(), Board::Xiao.sd_fwid());
        assert!(!Board::SeeedSensecapSolar.requires_probe_serial());
        assert_eq!(
            Board::parse("seeed-sensecap-solar"),
            Some(Board::SeeedSensecapSolar)
        );
        assert_eq!(Board::parse("solar-p1"), Some(Board::SeeedSensecapSolar));
        for near in [
            "solar",
            "p1",
            "sensecap",
            "seeed_sensecap_solar",
            "Solar-P1",
        ] {
            assert_eq!(Board::parse(near), None, "{near}");
        }
    }

    #[test]
    fn heltec_t114_rows_are_released_as_untested_and_headless() {
        let gps: &[Feature] = &[Feature::Gps];
        let want: [(Role, &str, u32, &[Feature]); 7] = [
            (Role::Companion, "heltec_t114_companion", 560, gps),
            (Role::Repeater, "heltec_t114_repeater", 450, gps),
            (Role::RoomServer, "heltec_t114_room_server", 360, gps),
            (Role::Sensor, "heltec_t114_sensor", 360, gps),
            (Role::Kiss, "heltec_t114_kiss", 240, &[]),
            (Role::Maint, "heltec_t114_maint", 48, &[]),
            (Role::Wipe, "heltec_t114_wipe", 48, &[]),
        ];
        let rows = IMAGES
            .iter()
            .filter(|i| i.board == Board::HeltecT114)
            .count();
        assert_eq!(rows, want.len());
        for (role, bin, kib, feats) in want {
            let i = find(Board::HeltecT114, role).unwrap();
            assert_eq!((i.bin, i.target_kib, i.base), (bin, kib, 0x26000));
            assert_eq!(i.chip, Chip::Nrf52840);
            assert_eq!(i.release, !role.is_tool(), "{bin}");
            assert_eq!(i.shipped, !role.is_tool(), "{bin}");
            // Headless: no display feature on any image.
            assert_eq!(i.features, feats, "{bin}");
        }
        assert_eq!(Board::HeltecT114.status(), BoardStatus::Untested);
        assert_eq!(Board::HeltecT114.title(), "Heltec Mesh Node T114");
        // The T1's SoftDevice (S140 6.1.1), so the T1's legacy DFU packages and app base.
        assert_eq!(Board::HeltecT114.sd_fwid(), Board::HeltecT1.sd_fwid());
        assert_eq!(Board::HeltecT114.sd_fwid(), Some(0x00B6));
        assert!(!Board::HeltecT114.requires_probe_serial());
        assert_eq!(Board::parse("heltec-t114"), Some(Board::HeltecT114));
        assert_eq!(Board::parse("t114"), Some(Board::HeltecT114));
        for near in ["t14", "t11", "heltec-t14", "heltec_t114", "T114"] {
            assert_eq!(Board::parse(near), None, "{near}");
        }
    }

    #[test]
    fn qspi_only_on_the_boards_with_external_flash() {
        for i in &IMAGES {
            let has = i.features.contains(&Feature::Qspi);
            let want = i.chip == Chip::Nrf52840
                && matches!(
                    i.board,
                    Board::Xiao
                        | Board::Techo
                        | Board::SeeedSensecapSolar
                        | Board::SeeedWioTrackerL1
                        | Board::ElecrowThinkNodeM1
                );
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
                    assert!(
                        matches!(f, Feature::P256Selftest | Feature::Lr2021),
                        "{} has {f}",
                        i.bin
                    );
                } else {
                    assert_ne!(*f, Feature::Lr2021, "{} has {f}", i.bin);
                }
                if i.chip == Chip::Esp32s3 {
                    assert!(
                        matches!(
                            f,
                            Feature::Wifi
                                | Feature::Ota
                                | Feature::Rs232Bridge
                                | Feature::EspnowBridge
                                | Feature::CompanionWifi
                                | Feature::TdeckUi
                                | Feature::UiStress
                                | Feature::HandheldOta
                                | Feature::LuaApps
                                | Feature::LightSleep
                                | Feature::PaFan
                                | Feature::ExternalPa
                                | Feature::Axp2101
                        ),
                        "{} has {f}",
                        i.bin
                    );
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
            // The LR2021 driver exactly on the LR2021 carrier's images.
            assert_eq!(
                i.features.contains(&Feature::Lr2021),
                i.board == Board::Xiao54Lr2021,
                "{}",
                i.bin
            );
            // The broker uplink (WiFi) exactly on the ESP32-S3 observer and the `*-uplink`
            // images; the observer exists only on the ESP32-S3.
            assert_eq!(
                i.features.contains(&Feature::Wifi),
                i.chip == Chip::Esp32s3
                    && matches!(
                        i.role,
                        Role::Observer | Role::RepeaterUplink | Role::RoomServerUplink
                    ),
                "{}",
                i.bin
            );
            if matches!(
                i.role,
                Role::Observer | Role::RepeaterUplink | Role::RoomServerUplink
            ) {
                assert_eq!(i.chip, Chip::Esp32s3, "{}", i.bin);
            }
            // The OTA hotspot (`ota-ap`) on the companion, repeater, room server and the RS-232
            // bridge (the ESP-NOW bridge has it through `espnow-bridge`); not the observer and the
            // uplink images (their upload page runs on their station), the
            // sensor, the KISS modem or the T-Deck companion (no WiFi on it).
            assert_eq!(
                i.features.contains(&Feature::Ota),
                i.chip == Chip::Esp32s3
                    && i.board != Board::LilygoTdeck
                    && matches!(
                        i.role,
                        Role::Companion
                            | Role::Repeater
                            | Role::RoomServer
                            | Role::RepeaterBridgeRs232
                    ),
                "{}",
                i.bin
            );
            // The companion's WiFi exactly on the XIAO ESP32-S3, RAK3112, Heltec V4-R8, T-Beam 1W
            // and Station G2 companions (they have the 8 MB PSRAM it needs; the Heltec V3 and V4 do not; the
            // T-Deck's has no WiFi).
            assert_eq!(
                i.features.contains(&Feature::CompanionWifi),
                matches!(
                    i.board,
                    Board::XiaoEsp32s3
                        | Board::Rak3112
                        | Board::HeltecV4R8
                        | Board::LilygoTbeam1w
                        | Board::StationG2
                ) && i.role == Role::Companion,
                "{}",
                i.bin
            );
            // Light sleep exactly on the XIAO ESP32-S3, RAK3112, T-Beam, Station G2 repeater, room-server and
            // sensor images. The Heltec boards (they hold the radio's lines across a sleep in
            // ZephCore, which EmberMesh does not do yet), the uplink, observer, bridge,
            // companion and KISS images never sleep: esp-radio holds a wake lock while it runs,
            // and KISS is a USB link.
            assert_eq!(
                i.features.contains(&Feature::LightSleep),
                i.chip == Chip::Esp32s3
                    && matches!(
                        i.board,
                        Board::XiaoEsp32s3
                            | Board::Rak3112
                            | Board::LilygoTbeam1w
                            | Board::StationG2
                            | Board::LilygoTbeamSupreme
                    )
                    && matches!(i.role, Role::Repeater | Role::RoomServer | Role::Sensor),
                "{}",
                i.bin
            );
            // The T-Deck UI exactly on the T-Deck companion, and its stress bench feature exactly
            // on the T-Deck's debug-only row.
            assert_eq!(
                i.features.contains(&Feature::TdeckUi),
                i.board == Board::LilygoTdeck && i.role == Role::Companion,
                "{}",
                i.bin
            );
            // The handheld WiFi and OTA groundwork exactly on the T-Deck companion.
            assert_eq!(
                i.features.contains(&Feature::HandheldOta),
                i.board == Board::LilygoTdeck && i.role == Role::Companion,
                "{}",
                i.bin
            );
            // Lua apps exactly on the T-Deck companion.
            assert_eq!(
                i.features.contains(&Feature::LuaApps),
                i.board == Board::LilygoTdeck && i.role == Role::Companion,
                "{}",
                i.bin
            );
            assert_eq!(
                i.features.contains(&Feature::UiStress),
                i.board == Board::LilygoTdeck && i.role == Role::Bringup,
                "{}",
                i.bin
            );
            // Each bridge feature exactly on its bridge image, never with `wifi` or `gps`, and
            // no ESP-NOW off the ESP32-S3.
            assert_eq!(
                i.features.contains(&Feature::Rs232Bridge),
                i.role == Role::RepeaterBridgeRs232,
                "{}",
                i.bin
            );
            assert_eq!(
                i.features.contains(&Feature::EspnowBridge),
                i.role == Role::RepeaterBridgeEspnow,
                "{}",
                i.bin
            );
            if i.role.is_bridge() {
                assert!(
                    !i.features.contains(&Feature::Wifi) && !i.features.contains(&Feature::Gps),
                    "{}",
                    i.bin
                );
            }
            if i.role == Role::RepeaterBridgeEspnow {
                assert_eq!(i.chip, Chip::Esp32s3, "{}", i.bin);
            }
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
        // The panel size goes with the board: every T-Echo Lite image with a screen has it, and
        // no other board's.
        for i in &IMAGES {
            let lite = i.board == Board::LilygoTechoLite && i.features.contains(&Feature::Epd);
            assert_eq!(i.features.contains(&Feature::Epd192x176), lite, "{}", i.bin);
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
    fn every_nrf52_board_has_a_wipe_tool_image() {
        for b in [
            Board::Xiao,
            Board::HeltecT1,
            Board::Rak3401,
            Board::Techo,
            Board::Rak4631,
            Board::HeltecT096,
            Board::SeeedT1000e,
            Board::SeeedSensecapSolar,
            Board::HeltecT114,
            Board::SeeedWioTrackerL1,
            Board::RakWismeshTag,
            Board::ElecrowThinkNodeM3,
            Board::ElecrowThinkNodeM1,
            Board::LilygoTechoLite,
        ] {
            let i = find(b, Role::Wipe).unwrap_or_else(|| panic!("{b} has no wipe image"));
            let m = find(b, Role::Maint).unwrap();
            assert!(!i.shipped && i.chip == Chip::Nrf52840, "{}", i.bin);
            assert!(i.bin.ends_with("_wipe"), "{}", i.bin);
            // Same app base and external flash driver as the maint image of the board.
            assert_eq!((i.base, i.features), (m.base, m.features), "{}", i.bin);
        }
        assert!(find(Board::Xiao54, Role::Wipe).is_none());
        assert_eq!(Role::parse("wipe"), Some(Role::Wipe));
        assert!(Role::Wipe.is_tool() && !Role::Wipe.is_dev());
    }

    #[test]
    fn every_nrf52_board_has_a_maint_tool_image() {
        for b in [
            Board::Xiao,
            Board::HeltecT1,
            Board::Rak3401,
            Board::Techo,
            Board::Rak4631,
            Board::HeltecT096,
            Board::SeeedT1000e,
            Board::SeeedSensecapSolar,
            Board::HeltecT114,
            Board::SeeedWioTrackerL1,
            Board::RakWismeshTag,
            Board::ElecrowThinkNodeM3,
            Board::ElecrowThinkNodeM1,
            Board::LilygoTechoLite,
        ] {
            let i = find(b, Role::Maint).unwrap_or_else(|| panic!("{b} has no maint image"));
            assert!(!i.shipped && i.chip == Chip::Nrf52840, "{}", i.bin);
            assert!(i.bin.ends_with("_maint"), "{}", i.bin);
        }
        assert!(find(Board::Xiao54, Role::Maint).is_none());
        assert_eq!(Role::parse("maint"), Some(Role::Maint));
    }

    #[test]
    fn size_targets_follow_the_role() {
        for i in IMAGES.iter().filter(|i| i.chip != Chip::Esp32s3) {
            let display = matches!(
                i.board,
                Board::HeltecT1
                    | Board::HeltecT096
                    | Board::Techo
                    | Board::ElecrowThinkNodeM1
                    | Board::LilygoTechoLite
            );
            let want = match i.role {
                Role::Companion if display => 600,
                Role::Companion => 560,
                Role::Repeater | Role::RepeaterBridgeRs232 => 450,
                Role::RoomServer | Role::Sensor => 360,
                Role::Kiss => 240,
                Role::Maint | Role::Wipe => 48,
                Role::Bringup | Role::P256Selftest => 0,
                Role::Observer
                | Role::RepeaterUplink
                | Role::RoomServerUplink
                | Role::RepeaterBridgeEspnow => {
                    unreachable!("{} is an ESP32-S3 role", i.bin)
                }
            };
            assert_eq!(i.target_kib, want, "{}", i.bin);
        }
    }

    /// The T-Deck has one image, the companion with the display UI: built by `build all`, released,
    /// and the only image with `tdeck-ui`.
    #[test]
    fn the_tdeck_companion_is_released() {
        let rows: Vec<_> = IMAGES
            .iter()
            .filter(|i| i.board == Board::LilygoTdeck && i.shipped)
            .collect();
        assert_eq!(rows.len(), 1);
        let t = rows[0];
        assert_eq!(
            (t.bin, t.role, t.chip, t.base),
            (
                "lilygo_tdeck_companion",
                Role::Companion,
                Chip::Esp32s3,
                ESP_BASE
            )
        );
        assert!(t.shipped && t.release);
        assert_eq!(
            t.features,
            &[Feature::TdeckUi, Feature::HandheldOta, Feature::LuaApps]
        );
        assert!(t.target_kib > 0 && t.target_kib * 1024 < t.fail_bytes());
        assert_eq!(t.fail_bytes(), 0x7B_C000);
        for i in IMAGES.iter().filter(|i| i.board != Board::LilygoTdeck) {
            assert!(!i.features.contains(&Feature::TdeckUi), "{}", i.bin);
        }
        assert_eq!(Board::LilygoTdeck.status(), BoardStatus::Released);
        assert_eq!(Board::parse("tdeck"), Some(Board::LilygoTdeck));
        assert_eq!(Board::LilygoTdeck.sd_fwid(), None);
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
        for i in IMAGES.iter().filter(|i| i.chip != Chip::Esp32s3) {
            let (target, min_free) = match i.role {
                Role::Companion => (560, 16),
                Role::Repeater | Role::RepeaterBridgeRs232 => (450, 64),
                Role::RoomServer | Role::Sensor => (360, 64),
                Role::Kiss => (240, 64),
                Role::Maint | Role::Wipe => (48, 64),
                Role::Bringup | Role::P256Selftest => (0, 0),
                Role::Observer
                | Role::RepeaterUplink
                | Role::RoomServerUplink
                | Role::RepeaterBridgeEspnow => {
                    unreachable!("{} is an ESP32-S3 role", i.bin)
                }
            };
            let target = match i.bin {
                "heltec_t1_companion"
                | "heltec_t096_companion"
                | "lilygo_techo_companion"
                | "elecrow_thinknode_m1_companion"
                | "lilygo_techo_lite_companion" => 600,
                _ => target,
            };
            assert_eq!(i.target_kib, target, "{} target", i.bin);
            assert_eq!(i.role.min_free_kib(), min_free, "{} free RAM", i.bin);
        }
    }

    /// Every image's main stack. `fw-nrf/memory_x.rs` holds the nRF sizes a second time; a build
    /// compares the two.
    #[test]
    fn main_stacks_per_image() {
        for i in IMAGES {
            let (release, dev) = match (i.chip, i.role) {
                (Chip::Esp32s3, Role::Companion) => (40, 40),
                (Chip::Esp32s3, _) => (32, 32),
                (Chip::Nrf52840, Role::Companion) => (32, 32),
                (Chip::Nrf54l15, Role::Companion) => (27, 25),
                _ => (24, 24),
            };
            assert_eq!(i.stack_kib(false), release, "{}", i.bin);
            assert_eq!(i.stack_kib(true), dev, "{}-dev", i.bin);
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
            ("ablabs-xiao-nrf54l15-lr2021", Board::Xiao54Lr2021),
            ("xiao54lr", Board::Xiao54Lr2021),
            ("xiao-esp32s3", Board::XiaoEsp32s3),
            ("xiaos3", Board::XiaoEsp32s3),
            ("rak3112", Board::Rak3112),
            ("lilygo-tdeck", Board::LilygoTdeck),
            ("tdeck", Board::LilygoTdeck),
            ("heltec-t096", Board::HeltecT096),
            ("t096", Board::HeltecT096),
            ("heltec-v3", Board::HeltecV3),
            ("hv3", Board::HeltecV3),
            ("heltec-v4", Board::HeltecV4),
            ("hv4", Board::HeltecV4),
            ("heltec-v4r8", Board::HeltecV4R8),
            ("hv4r8", Board::HeltecV4R8),
            ("rak4631", Board::Rak4631),
            ("seeed-t1000e", Board::SeeedT1000e),
            ("t1000e", Board::SeeedT1000e),
            ("lilygo-tbeam-1w", Board::LilygoTbeam1w),
            ("tbeam1w", Board::LilygoTbeam1w),
            ("seeed-sensecap-solar", Board::SeeedSensecapSolar),
            ("solar-p1", Board::SeeedSensecapSolar),
            ("heltec-t114", Board::HeltecT114),
            ("t114", Board::HeltecT114),
            ("seeed-wio-tracker-l1", Board::SeeedWioTrackerL1),
            ("wio-l1", Board::SeeedWioTrackerL1),
            ("rak-wismesh-tag", Board::RakWismeshTag),
            ("wismesh-tag", Board::RakWismeshTag),
            ("elecrow-thinknode-m3", Board::ElecrowThinkNodeM3),
            ("m3", Board::ElecrowThinkNodeM3),
            ("elecrow-thinknode-m1", Board::ElecrowThinkNodeM1),
            ("m1", Board::ElecrowThinkNodeM1),
            ("lilygo-techo-lite", Board::LilygoTechoLite),
            ("techo-lite", Board::LilygoTechoLite),
            ("station-g2", Board::StationG2),
            ("g2", Board::StationG2),
            ("lilygo-tbeam-supreme", Board::LilygoTbeamSupreme),
            ("tbeams3", Board::LilygoTbeamSupreme),
        ] {
            assert_eq!(Board::parse(s), Some(b), "{s}");
        }
        assert_eq!(Board::parse("XIAO"), None);
        assert_eq!(Board::parse(""), None);
    }

    #[test]
    fn esp32s3_rows_and_the_release_set() {
        let esp: Vec<_> = IMAGES
            .iter()
            .filter(|i| i.chip == Chip::Esp32s3 && i.shipped)
            .collect();
        assert_eq!(esp.len(), 64);
        // The one debug-only ESP32-S3 row: the T-Deck UI stress bench image.
        let bench: Vec<_> = IMAGES
            .iter()
            .filter(|i| i.chip == Chip::Esp32s3 && !i.shipped)
            .map(|i| (i.board, i.role, i.bin, i.features, i.release))
            .collect();
        assert_eq!(
            bench,
            [(
                Board::LilygoTdeck,
                Role::Bringup,
                "lilygo_tdeck_ui_stress",
                &[Feature::UiStress][..],
                false
            )]
        );
        for i in &esp {
            assert!(i.shipped && i.base == 0x10000, "{}", i.bin);
            let want: &[Feature] = match i.role {
                // The T-Deck companion: the display UI, no OTA hotspot.
                Role::Companion if i.board == Board::LilygoTdeck => {
                    &[Feature::TdeckUi, Feature::HandheldOta, Feature::LuaApps]
                }
                // The station images: the upload page runs on the station, no hotspot.
                Role::Observer | Role::RepeaterUplink | Role::RoomServerUplink => &[Feature::Wifi],
                // The Heltec V3 and V4 have too little PSRAM for the companion's WiFi.
                Role::Companion
                    if matches!(
                        i.board,
                        Board::HeltecV3 | Board::HeltecV4 | Board::LilygoTbeamSupreme
                    ) =>
                {
                    &[Feature::Ota]
                }
                Role::Companion => &[Feature::Ota, Feature::CompanionWifi],
                // Light sleep on the XIAO and RAK3112 servers that run no radio stack beyond the
                // OTA hotspot.
                Role::Repeater | Role::RoomServer
                    if matches!(
                        i.board,
                        Board::XiaoEsp32s3
                            | Board::Rak3112
                            | Board::LilygoTbeam1w
                            | Board::StationG2
                            | Board::LilygoTbeamSupreme
                    ) =>
                {
                    &[Feature::Ota, Feature::LightSleep]
                }
                Role::Repeater | Role::RoomServer => &[Feature::Ota],
                Role::Sensor
                    if matches!(
                        i.board,
                        Board::XiaoEsp32s3
                            | Board::Rak3112
                            | Board::LilygoTbeam1w
                            | Board::StationG2
                            | Board::LilygoTbeamSupreme
                    ) =>
                {
                    &[Feature::LightSleep]
                }
                Role::RepeaterBridgeRs232 => &[Feature::Ota, Feature::Rs232Bridge],
                Role::RepeaterBridgeEspnow => &[Feature::EspnowBridge],
                _ => &[],
            };
            // A board's own hardware feature comes first, on every image of the board.
            let own = match i.board {
                Board::LilygoTbeam1w => Some(Feature::PaFan),
                Board::StationG2 => Some(Feature::ExternalPa),
                Board::LilygoTbeamSupreme => Some(Feature::Axp2101),
                _ => None,
            };
            let rest = match own {
                Some(f) => {
                    assert_eq!(i.features.first(), Some(&f), "{}", i.bin);
                    &i.features[1..]
                }
                None => i.features,
            };
            assert_eq!(rest, want, "{}", i.bin);
            for f in [Feature::PaFan, Feature::ExternalPa, Feature::Axp2101] {
                assert!(!rest.contains(&f), "{}", i.bin);
            }
            assert_eq!(i.stem(false), i.bin);
            assert!(!i.dev_only());
        }
        // The XIAO ESP32-S3 and RAK3112 images are released, the observer, uplink and bridge
        // images only while `OBSERVER_RELEASED`, `UPLINK_RELEASED` and `BRIDGE_RELEASED` are set,
        // and the T-Deck's one companion; the RAK3112 has no light-sleep-less extras to count
        // apart: it has the same role set as the XIAO plus kiss.
        let released = |b: Board| esp.iter().filter(|i| i.release && i.board == b).count();
        let per_board = 5
            + usize::from(OBSERVER_RELEASED)
            + 2 * usize::from(UPLINK_RELEASED)
            + 2 * usize::from(BRIDGE_RELEASED);
        assert_eq!(released(Board::XiaoEsp32s3), per_board);
        assert_eq!(released(Board::Rak3112), per_board);
        // The T-Beam 1W has the RAK3112's image set.
        assert_eq!(released(Board::LilygoTbeam1w), per_board);
        // The Station G2 has no RS-232 bridge; the T-Beam Supreme has the Heltec V3's six.
        assert_eq!(
            released(Board::StationG2),
            per_board - usize::from(BRIDGE_RELEASED)
        );
        assert_eq!(released(Board::LilygoTbeamSupreme), 6);
        assert_eq!(released(Board::LilygoTdeck), 1);
        // The three Heltec boards: the six node images each, all released.
        for b in [Board::HeltecV3, Board::HeltecV4, Board::HeltecV4R8] {
            assert_eq!(released(b), 6, "{b}");
        }
        assert_eq!(
            esp.iter().filter(|i| i.release).count(),
            4 * per_board - usize::from(BRIDGE_RELEASED) + 1 + 24
        );
        // The RAK3112 companion is the XIAO's companion on the other board: same features, same
        // target, released as untested too.
        let (xc, rc) = (
            find(Board::XiaoEsp32s3, Role::Companion).unwrap(),
            find(Board::Rak3112, Role::Companion).unwrap(),
        );
        assert_eq!((rc.bin, rc.release), ("rak3112_companion", true));
        assert_eq!(
            (rc.features, rc.target_kib),
            (xc.features, ESP_COMPANION_TARGET)
        );
        assert_eq!(
            find(Board::Rak3112, Role::Kiss).map(|i| i.release),
            Some(true)
        );
        // The observer: one row per ESP32-S3 board, released with the same flag.
        let xo = find(Board::XiaoEsp32s3, Role::Observer).unwrap();
        assert_eq!(
            (xo.bin, xo.release),
            ("xiao_esp32s3_observer", OBSERVER_RELEASED)
        );
        let ro = find(Board::Rak3112, Role::Observer).unwrap();
        assert_eq!(
            (ro.bin, ro.release),
            ("rak3112_observer", OBSERVER_RELEASED)
        );
        assert!(xo.target_kib > ESP_TARGET && xo.target_kib == ro.target_kib);
        // The plain rows share the OTA target and the uplink rows the uplink target; the uplink
        // images are released like the plain ones while `UPLINK_RELEASED` (the RAK3112's too), and each is named for its plain image.
        for (plain, up) in [
            (Role::Repeater, Role::RepeaterUplink),
            (Role::RoomServer, Role::RoomServerUplink),
        ] {
            assert_eq!(up.base(), plain);
            assert_eq!(plain.base(), plain);
            for b in [Board::XiaoEsp32s3, Board::Rak3112] {
                let (p, u) = (find(b, plain).unwrap(), find(b, up).unwrap());
                assert_eq!(p.target_kib, ESP_OTA_SLEEP_TARGET, "{b} {plain}");
                assert_eq!(u.target_kib, ESP_UPLINK_TARGET, "{b} {up}");
                assert_eq!(u.bin, format!("{}_uplink", p.bin));
                assert_eq!(u.release, p.release && UPLINK_RELEASED, "{b} {up}");
            }
        }
        assert_eq!(Role::Repeater.base(), Role::Repeater);
        for i in &esp {
            assert!(i.target_kib * 1024 < i.fail_bytes(), "{}", i.bin);
        }
        assert_eq!(Role::Observer.min_free_kib(), 64);
        for b in [
            Board::Xiao,
            Board::HeltecT1,
            Board::Rak3401,
            Board::Techo,
            Board::Xiao54,
            Board::Xiao54Lr2021,
            Board::Rak4631,
            Board::HeltecT096,
            Board::SeeedT1000e,
            Board::SeeedSensecapSolar,
            Board::HeltecT114,
            Board::SeeedWioTrackerL1,
            Board::RakWismeshTag,
            Board::ElecrowThinkNodeM3,
            Board::ElecrowThinkNodeM1,
            Board::LilygoTechoLite,
        ] {
            assert!(find(b, Role::Observer).is_none(), "{b}");
        }
        // Every nRF image is released exactly when it is shipped (the Heltec T096's too), except
        // the LR2021 carrier's (built, never released until the hardware tests and the soak) and
        // the bridge images (until `BRIDGE_RELEASED`).
        for i in IMAGES.iter().filter(|i| i.chip != Chip::Esp32s3) {
            if i.board == Board::Xiao54Lr2021 {
                assert!(!i.release, "{}", i.bin);
            } else if i.role.is_bridge() {
                assert_eq!(i.release, i.shipped && BRIDGE_RELEASED, "{}", i.bin);
            } else {
                assert_eq!(i.release, i.shipped, "{}", i.bin);
            }
        }
        // `rak` stays the RAK3401; the RAK4631 has no short alias.
        assert_eq!(Board::parse("rak"), Some(Board::Rak3401));
        assert_eq!(Board::parse("rak4631"), Some(Board::Rak4631));
        assert_eq!(Board::Rak4631.name(), "rak4631");
        assert_eq!(Board::Rak4631.alias(), "rak4631");
        assert_eq!(Chip::Esp32s3.limit() - 0x10000, Chip::Esp32s3.fail_bytes());
    }

    /// The marker an ESP32-S3 image carries is `embermesh-<alias>-`, and the bins are told apart
    /// by prefix (`heltec_v4_` against `heltec_v4r8_`): no board's `<prefix>_` starts another
    /// board's bin.
    #[test]
    fn no_esp_bin_prefix_is_a_prefix_of_another_boards_bins() {
        let boards: Vec<_> = Board::ALL
            .into_iter()
            .filter(|b| b.chip() == Chip::Esp32s3)
            .collect();
        for a in &boards {
            let pre = format!("{}_", a.name().replace('-', "_"));
            for i in IMAGES.iter().filter(|i| i.chip == Chip::Esp32s3) {
                assert_eq!(i.bin.starts_with(&pre), i.board == *a, "{pre} vs {}", i.bin);
            }
            for b in boards.iter().filter(|b| *b != a) {
                let other = format!("{}_", b.name().replace('-', "_"));
                assert!(!other.starts_with(&pre), "{pre} vs {other}");
                // The markers end in `-`, so an alias that extends another's stays distinct.
                let (ma, mb) = (
                    format!("embermesh-{}-", a.alias()),
                    format!("embermesh-{}-", b.alias()),
                );
                assert!(!mb.starts_with(&ma), "{ma} vs {mb}");
            }
        }
    }

    /// The Heltec WiFi LoRa 32 rows: six released images per board, untested; the BLE-only
    /// companions on the boards without the PSRAM for the companion's WiFi.
    #[test]
    fn heltec_wifi_lora_rows_are_released_as_untested() {
        for (b, alias, title, pre, wifi) in [
            (
                Board::HeltecV3,
                "hv3",
                "Heltec WiFi LoRa 32 V3",
                "heltec_v3",
                false,
            ),
            (
                Board::HeltecV4,
                "hv4",
                "Heltec WiFi LoRa 32 V4",
                "heltec_v4",
                false,
            ),
            (
                Board::HeltecV4R8,
                "hv4r8",
                "Heltec WiFi LoRa 32 V4-R8",
                "heltec_v4r8",
                true,
            ),
        ] {
            assert_eq!((b.alias(), b.title()), (alias, title));
            assert_eq!(b.status(), BoardStatus::Untested);
            assert_eq!(b.chip(), Chip::Esp32s3);
            assert_eq!(b.sd_fwid(), None);
            let rows: Vec<_> = IMAGES.iter().filter(|i| i.board == b).collect();
            assert_eq!(rows.len(), 6, "{b}");
            for role in [
                "companion",
                "repeater",
                "room_server",
                "sensor",
                "kiss",
                "observer",
            ] {
                let i = rows
                    .iter()
                    .find(|i| i.bin == format!("{pre}_{role}"))
                    .unwrap();
                assert!(i.shipped && i.release, "{}", i.bin);
            }
            let c = find(b, Role::Companion).unwrap();
            assert_eq!(c.features.contains(&Feature::CompanionWifi), wifi);
            // The Heltec targets: the V4-R8 shares the V4's but for its companion.
            let (comp, ota, plain, obs) = match b {
                Board::HeltecV3 => (
                    HELTEC_V3_COMPANION_TARGET,
                    HELTEC_V3_OTA_TARGET,
                    HELTEC_V3_TARGET,
                    HELTEC_V3_OBSERVER_TARGET,
                ),
                Board::HeltecV4 => (
                    HELTEC_V4_COMPANION_TARGET,
                    HELTEC_V4_OTA_TARGET,
                    HELTEC_V4_TARGET,
                    HELTEC_V4_OBSERVER_TARGET,
                ),
                _ => (
                    HELTEC_V4R8_COMPANION_TARGET,
                    HELTEC_V4_OTA_TARGET,
                    HELTEC_V4_TARGET,
                    HELTEC_V4_OBSERVER_TARGET,
                ),
            };
            let target = |r| find(b, r).unwrap().target_kib;
            assert_eq!(target(Role::Companion), comp, "{b}");
            assert_eq!(
                (target(Role::Repeater), target(Role::RoomServer)),
                (ota, ota),
                "{b}"
            );
            assert_eq!((target(Role::Sensor), target(Role::Kiss)), (plain, plain));
            assert_eq!(target(Role::Observer), obs, "{b}");
            for role in [
                Role::RepeaterUplink,
                Role::RepeaterBridgeRs232,
                Role::RepeaterBridgeEspnow,
            ] {
                assert!(find(b, role).is_none(), "{b} {role}");
            }
        }
    }

    /// The ESP32-S3 size limit is the smallest OTA slot of the firmware's partition tables, and
    /// the image base is `ota_0`, the slot a USB flash writes.
    #[test]
    fn the_esp_limit_is_the_smallest_ota_slot() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../fw-esp/partitions");
        let num = |s: &str| u32::from_str_radix(s.trim().trim_start_matches("0x"), 16).unwrap();
        let mut smallest = u32::MAX;
        for file in ["xiao_esp32s3.csv", "rak3112.csv", "lilygo_tdeck.csv"] {
            let text = std::fs::read_to_string(dir.join(file)).unwrap();
            let mut slots = 0;
            for line in text.lines() {
                let cols: Vec<&str> = line.split('#').next().unwrap().split(',').collect();
                if cols.len() == 5 && cols[1].trim() == "app" {
                    let (sub, off, len) = (cols[2].trim(), num(cols[3]), num(cols[4]));
                    assert!(sub == "ota_0" || sub == "ota_1", "{file}: {line}");
                    if sub == "ota_0" {
                        assert_eq!(off, ESP_BASE, "{file}");
                    }
                    smallest = smallest.min(len);
                    slots += 1;
                }
            }
            assert_eq!(slots, 2, "{file}");
        }
        assert_eq!(Chip::Esp32s3.fail_bytes(), smallest);
        assert_eq!(Chip::Esp32s3.fail_bytes(), 0x1B_C000);
        assert!(
            IMAGES
                .iter()
                .filter(|i| i.chip == Chip::Esp32s3)
                .all(|i| i.base == ESP_BASE && i.target_kib * 1024 < i.fail_bytes())
        );
        // Without a board limit, every ESP32-S3 image fits the smallest slot of all tables.
        for i in IMAGES.iter().filter(|i| i.chip == Chip::Esp32s3) {
            if i.board.fail_bytes().is_none() {
                assert!(i.target_kib * 1024 < smallest, "{}", i.bin);
            }
        }
    }

    /// The start-up time of the radio's TCXO: ZephCore's 5 ms, but 10 ms on the T-Echo Lite,
    /// which ZephCore does not have.
    #[test]
    fn the_tcxo_start_up_time_is_the_reference_one() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        for (file, us) in [
            ("fw-nrf/src/boards/lilygo_techo.rs", "5_000"),
            ("fw-nrf/src/boards/elecrow_thinknode_m1.rs", "5_000"),
            ("fw-nrf/src/boards/xiao_nrf54l15.rs", "5_000"),
            ("fw-esp/src/boards/xiao_esp32s3.rs", "5_000"),
            ("fw-esp/src/boards/station_g2.rs", "5_000"),
            ("fw-nrf/src/boards/lilygo_techo_lite.rs", "10_000"),
        ] {
            let text = std::fs::read_to_string(root.join(file)).unwrap();
            assert!(text.contains(&format!("startup_us: {us},")), "{file}");
        }
    }

    /// The smallest app slot of one partition table in `fw-esp/partitions`.
    fn smallest_slot(file: &str) -> u32 {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../fw-esp/partitions");
        let num = |s: &str| u32::from_str_radix(s.trim().trim_start_matches("0x"), 16).unwrap();
        let text = std::fs::read_to_string(dir.join(file)).unwrap();
        text.lines()
            .map(|l| l.split('#').next().unwrap().split(',').collect::<Vec<_>>())
            .filter(|c| c.len() == 5 && c[1].trim() == "app")
            .map(|c| num(c[4]))
            .min()
            .unwrap()
    }

    /// A board's own fail limit is the smallest OTA slot of its own partition table, and only
    /// the T-Deck has one: every other image keeps its chip's limit.
    #[test]
    fn board_fail_limits_follow_their_own_slots() {
        assert_eq!(Board::LilygoTdeck.fail_bytes(), Some(0x7B_C000));
        assert_eq!(smallest_slot("lilygo_tdeck.csv"), 0x7B_C000);
        // Larger than the chip-wide limit, so the override only ever loosens the T-Deck's gate.
        assert!(0x7B_C000 > Chip::Esp32s3.fail_bytes());
        for b in Board::ALL {
            if b != Board::LilygoTdeck {
                assert_eq!(b.fail_bytes(), None, "{b}");
            }
        }
        for i in IMAGES {
            let want = if i.board == Board::LilygoTdeck {
                0x7B_C000
            } else {
                i.chip.fail_bytes()
            };
            assert_eq!(i.fail_bytes(), want, "{}", i.bin);
        }
        // The chip-wide limits are unchanged.
        assert_eq!(Chip::Esp32s3.fail_bytes(), 0x1B_C000);
        assert_eq!(Chip::Nrf52840.fail_bytes(), 640 * 1024);
        assert_eq!(Chip::Nrf54l15.fail_bytes(), 0x14_A000);
    }

    #[test]
    fn only_nrf52_boards_have_a_softdevice_id() {
        for b in Board::ALL {
            let chip = IMAGES.iter().find(|i| i.board == b).unwrap().chip;
            assert_eq!(b.sd_fwid().is_some(), chip == Chip::Nrf52840, "{b}");
        }
        assert_eq!(Board::Rak3401.sd_fwid(), Some(0x00B6));
        assert_eq!(Board::HeltecT1.sd_fwid(), Some(0x00B6));
        assert_eq!(Board::HeltecT096.sd_fwid(), Some(0x00B6));
        assert_eq!(Board::Techo.sd_fwid(), Some(0x00B6));
        assert_eq!(Board::Xiao.sd_fwid(), Some(0x0123));
    }

    #[test]
    fn the_usage_lists_every_role() {
        // The line `roles:` and its indented continuation.
        let mut lines = crate::cli::USAGE
            .lines()
            .skip_while(|l| !l.starts_with("roles:"));
        let first = lines.next().unwrap();
        let rest = lines.take_while(|l| l.starts_with(' '));
        let listed: Vec<_> = first["roles:".len()..]
            .split_whitespace()
            .chain(rest.flat_map(str::split_whitespace))
            .collect();
        let all: Vec<_> = Role::ALL.iter().map(|r| r.name()).collect();
        assert_eq!(listed, all);
    }

    #[test]
    fn role_names_parse_with_either_separator() {
        assert_eq!(Role::parse("room_server"), Some(Role::RoomServer));
        assert_eq!(Role::parse("room-server"), Some(Role::RoomServer));
        assert_eq!(Role::parse("p256_selftest"), Some(Role::P256Selftest));
        assert_eq!(Role::parse("observer"), Some(Role::Observer));
        assert_eq!(Role::parse("repeater_uplink"), Some(Role::RepeaterUplink));
        assert_eq!(Role::parse("room-uplink"), Some(Role::RoomServerUplink));
        assert_eq!(
            Role::parse("room-server-uplink"),
            Some(Role::RoomServerUplink)
        );
        assert_eq!(Feature::Wifi.name(), "wifi");
        assert_eq!(Feature::CompanionWifi.name(), "companion-wifi");
        assert_eq!(Feature::HandheldOta.name(), "handheld-hotspot");
        assert_eq!(Feature::LuaApps.name(), "lua-apps");
        assert_eq!(Role::parse("nope"), None);
    }

    #[test]
    fn the_lr2021_carrier_rows_are_as_designed() {
        let rows: Vec<_> = IMAGES
            .iter()
            .filter(|i| i.board == Board::Xiao54Lr2021)
            .map(|i| (i.role, i.bin, i.target_kib, i.shipped, i.release, i.base))
            .collect();
        assert_eq!(
            rows,
            [
                (
                    Role::Companion,
                    "ablabs_xiao_nrf54l15_lr2021_companion",
                    560,
                    true,
                    false,
                    0
                ),
                (
                    Role::Repeater,
                    "ablabs_xiao_nrf54l15_lr2021_repeater",
                    450,
                    true,
                    false,
                    0
                ),
                (Role::Bringup, "bringup_nrf54_lr2021", 0, false, false, 0),
            ]
        );
        assert!(
            IMAGES
                .iter()
                .filter(|i| i.board == Board::Xiao54Lr2021)
                .all(|i| i.chip == Chip::Nrf54l15 && i.features == [Feature::Lr2021])
        );
        assert_eq!(Feature::Lr2021.name(), "lr2021");
        // Only the carrier needs `--serial`; the maintainers' xiao54 keeps its default probe.
        for b in Board::ALL {
            assert_eq!(b.requires_probe_serial(), b == Board::Xiao54Lr2021, "{b}");
        }
    }

    /// The bridge images: RS-232 on the XIAO nRF52840, the RAK3401 and both ESP32-S3 boards,
    /// ESP-NOW on the ESP32-S3 boards only; none on the T1, the T-Echo or the nRF54L15 boards (no
    /// free UART pins). Each runs the repeater role, so OTA moves a node between it and the plain
    /// repeater, and they are released only while `BRIDGE_RELEASED` (on the RAK3112 too, marked untested).
    #[test]
    fn bridge_rows_are_as_designed() {
        let rows: Vec<_> = IMAGES
            .iter()
            .filter(|i| i.role.is_bridge())
            .map(|i| (i.board, i.role, i.bin))
            .collect();
        assert_eq!(
            rows,
            [
                (
                    Board::Xiao,
                    Role::RepeaterBridgeRs232,
                    "xiao_nrf52840_repeater_bridge_rs232"
                ),
                (
                    Board::Rak3401,
                    Role::RepeaterBridgeRs232,
                    "rak3401_1w_repeater_bridge_rs232"
                ),
                (
                    Board::XiaoEsp32s3,
                    Role::RepeaterBridgeRs232,
                    "xiao_esp32s3_repeater_bridge_rs232"
                ),
                (
                    Board::XiaoEsp32s3,
                    Role::RepeaterBridgeEspnow,
                    "xiao_esp32s3_repeater_bridge_espnow"
                ),
                (
                    Board::Rak3112,
                    Role::RepeaterBridgeRs232,
                    "rak3112_repeater_bridge_rs232"
                ),
                (
                    Board::Rak3112,
                    Role::RepeaterBridgeEspnow,
                    "rak3112_repeater_bridge_espnow"
                ),
                (
                    Board::LilygoTbeam1w,
                    Role::RepeaterBridgeRs232,
                    "lilygo_tbeam_1w_repeater_bridge_rs232"
                ),
                (
                    Board::LilygoTbeam1w,
                    Role::RepeaterBridgeEspnow,
                    "lilygo_tbeam_1w_repeater_bridge_espnow"
                ),
                (
                    Board::StationG2,
                    Role::RepeaterBridgeEspnow,
                    "station_g2_repeater_bridge_espnow"
                ),
            ]
        );
        for i in IMAGES.iter().filter(|i| i.role.is_bridge()) {
            assert_eq!(i.role.base(), Role::Repeater, "{}", i.bin);
            assert!(i.shipped, "{}", i.bin);
            assert_eq!(i.release, BRIDGE_RELEASED, "{}", i.bin);
            let plain = find(i.board, Role::Repeater).unwrap();
            assert_eq!(i.base, plain.base, "{}", i.bin);
            assert_eq!(
                i.bin,
                format!("{}_{}", plain.bin, i.role.name()[9..].replace('-', "_"))
            );
            assert!(i.target_kib >= plain.target_kib, "{}", i.bin);
        }
        for (s, r) in [
            ("repeater-bridge-rs232", Role::RepeaterBridgeRs232),
            ("repeater_bridge_espnow", Role::RepeaterBridgeEspnow),
        ] {
            assert_eq!(Role::parse(s), Some(r));
        }
        assert_eq!(Feature::Rs232Bridge.name(), "rs232-bridge");
        assert_eq!(Feature::EspnowBridge.name(), "espnow-bridge");
        assert!(!Role::Repeater.is_bridge() && !Role::RepeaterUplink.is_bridge());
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
