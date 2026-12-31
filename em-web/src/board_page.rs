//! What the web flasher shows for each board: its name, the USB ids its port chooser filters on,
//! the texts that help a person pick and connect the board, and how to bring an nRF52840
//! bootloader up by hand. The flasher reads all of it from `boards()`, so a new board needs its
//! page here and no change in the flasher.
//!
//! Plain static data, so `cargo test` covers it on the host.

use em_backup::drive::BootInfo;

use crate::{CP210X, JTAG};

/// A USB id the browser's port chooser filters on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UsbFilter {
    /// Vendor id.
    pub vid: u16,
    /// Product id; `None` matches any product of the vendor.
    pub pid: Option<u16>,
}

/// The USB ids of a board's serial ports. All empty for nRF54L15, which is reached through a
/// WebUSB probe.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BoardPorts {
    /// The running app's port.
    pub app: &'static [UsbFilter],
    /// The port in the bootloader.
    pub bootloader: &'static [UsbFilter],
    /// The ids that only ever mean the bootloader's serial-only DFU mode (no UF2 drive). Empty
    /// where that mode has the same id as the drive's, so it cannot be told from the id.
    pub serial_only: &'static [UsbFilter],
    /// The maint tool's port.
    pub maint: &'static [UsbFilter],
}

/// How to bring an nRF52840 board's bootloader up by hand.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BootloaderHints {
    /// The reset control as a noun phrase; `None` when the board has none.
    pub reset: Option<&'static str>,
    /// For a board without a reset button: how to open the bootloader, as an imperative phrase
    /// with no full stop.
    pub enter: Option<&'static str>,
    /// For a board without a reset button: how to force a restart, as an imperative phrase with
    /// no parentheses (the flasher puts it inside a pair) and no full stop.
    pub restart: Option<&'static str>,
    /// The Bluetooth DFU advertising name: the OTAFIX bootloader's, or the stock one's on a board
    /// OTAFIX has no build for (the T-Echo Lite).
    pub ble_name: Option<&'static str>,
    /// The drive's volume label, of the same bootloader as `ble_name`.
    pub drive: Option<&'static str>,
    /// The drive label of the vendor's bootloader where it differs from `drive`.
    pub stock_drive: Option<&'static str>,
    /// Extra sentences for when the drive's Board-ID is unknown.
    pub unknown_id_note: Option<&'static str>,
}

/// Everything the web flasher shows about one board.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BoardPage {
    /// The name a person knows the board by.
    pub title: &'static str,
    /// Who makes it.
    pub maker: &'static str,
    /// Other words people search this board by, space separated; empty for none.
    pub aliases: &'static str,
    /// ESP32-S3: the boards it is easily taken for.
    pub check: Option<&'static str>,
    /// The board has a power amplifier: what to do about the antenna.
    pub antenna: Option<&'static str>,
    /// The board has a built-in screen that no image drives yet: what the person sees. A change
    /// that adds screen support for the board must set this back to `None`.
    pub screen: Option<&'static str>,
    /// How to connect it, where that differs from other boards.
    pub connect: Option<&'static str>,
    /// How to put it in download mode by hand: completes "Could not connect (..., then retry)".
    pub download_mode: Option<&'static str>,
    /// The serial port ids.
    pub ports: BoardPorts,
    /// nRF52840 only.
    pub hints: Option<BootloaderHints>,
    /// The OTAFIX update passed on the bench on this board (updater, double-press back to USB,
    /// wipe, data restore, app install). Only these are offered the update; set it only after
    /// that run passes on the board.
    pub otafix_tested: bool,
    /// The GDFU install passed on the bench on this board (updater, radio update, double-press
    /// back to USB, data restore, app install). Set it only after that run passes on the
    /// board.
    pub gdfu_tested: bool,
    /// The web flasher's words for [`shared_bootloader_warning`], for a board whose bootloader
    /// identity another board has too. When the warning shows is em-backup's rule.
    pub shared_warning: Option<&'static str>,
}

/// The warning for a board em-backup warns about that has no words of its own.
pub const SHARED_WARNING: &str = "Another board can show this same bootloader, so the flasher cannot tell them apart. Make sure the board you picked really is the one attached.";

/// What to check before going on with `board` when the bootloader drive `info` describes may be
/// another board's too; `None` otherwise. The condition is
/// [`em_backup::drive::shared_bootloader_warning`]'s, the one `cargo xtask` uses; only the words
/// are the web flasher's.
pub fn shared_bootloader_warning(board: &str, info: &BootInfo) -> Option<&'static str> {
    em_backup::drive::shared_bootloader_warning(board, info)?;
    Some(
        page(board)
            .and_then(|p| p.shared_warning)
            .unwrap_or(SHARED_WARNING),
    )
}

/// The page of the board `name` (canonical name); `None` for an unknown name.
pub fn page(name: &str) -> Option<&'static BoardPage> {
    PAGES.iter().find_map(|(n, p)| (*n == name).then_some(p))
}

// ---- USB ids ----
// Only vendor and product id: that is all Web Serial can compare.

const fn id(vid: u16, pid: u16) -> UsbFilter {
    UsbFilter {
        vid,
        pid: Some(pid),
    }
}

/// EmberMesh nRF52840 app, repeater role. Source: fw-nrf/src/chip/nrf52/wired.rs (USB_VID 0x2FE3,
/// PID 0x0004).
const NRF_APP_REPEATER: UsbFilter = id(0x2FE3, 0x0004);
/// EmberMesh nRF52840 app, the other roles. Source: wired.rs (PID 0x0006).
const NRF_APP_NODE: UsbFilter = id(0x2FE3, 0x0006);
/// EmberMesh maint image. Source: fw-nrf/src/maint.rs (USB_PID 0x0008), VID from wired.rs.
const NRF_MAINT_ID: UsbFilter = id(0x2FE3, 0x0008);
const NRF_APP: &[UsbFilter] = &[NRF_APP_REPEATER, NRF_APP_NODE];
const NRF_MAINT: &[UsbFilter] = &[NRF_MAINT_ID];

/// Adafruit's vendor id with any product, for boards whose stock bootloader product id is not
/// verified (the Heltec T1, T096 and T114 HT-n5262 build ships only as a binary; the RAK3401
/// vendor build was not found; the stock Elecrow ThinkNode M3 bootloader's ids are not known).
/// Their OTAFIX ids are known and listed first. Source: Adafruit_nRF52_Bootloader
/// boards/*/board.h USB_DESC_VID 0x239A. Apps built on Adafruit's Arduino core share the vendor
/// id, so this filter alone does not make a port a bootloader.
const ADAFRUIT_VENDOR: UsbFilter = UsbFilter {
    vid: 0x239A,
    pid: None,
};

/// Seeed XIAO nRF52840 (non-Sense) bootloader, both modes.
/// Source: Adafruit_nRF52_Bootloader src/boards/xiao_nrf52840_ble/board.h USB_DESC_VID 0x2886,
/// USB_DESC_UF2_PID 0x0044, USB_DESC_CDC_ONLY_PID 0x0044.
const XIAO_BOOTLOADER: UsbFilter = id(0x2886, 0x0044);
/// Seeed XIAO nRF52840 Sense bootloader, both modes.
/// Source: Adafruit_nRF52_Bootloader src/boards/xiao_nrf52840_ble_sense/board.h USB_DESC_UF2_PID
/// 0x0045, USB_DESC_CDC_ONLY_PID 0x0045.
const XIAO_SENSE_BOOTLOADER: UsbFilter = id(0x2886, 0x0045);
/// LilyGo T-Echo bootloader, UF2 mode (drive and CDC).
/// Source: lyusupov/Adafruit_nRF52_Bootloader src/boards/lilygo_techo/board.h (0x239A, 0x0029);
/// matches xtask/src/backup/nrf52/uf2.rs 0x239A_0029.
const TECHO_BOOTLOADER: UsbFilter = id(0x239A, 0x0029);
/// LilyGo T-Echo bootloader, serial-only mode (CDC, no drive).
/// Source: same board.h, USB_DESC_CDC_ONLY_PID 0x002A.
const TECHO_SERIAL_ONLY: UsbFilter = id(0x239A, 0x002A);
/// Heltec T1 and T096 with the OTAFIX bootloader (UF2 and CDC-only alike). Both use this one id,
/// so it cannot tell them apart; the board the person picked does.
/// Source: oltaco/Adafruit_nRF52_Bootloader_OTAFIX tag 0.9.2-OTAFIX2.3-BP1.4
/// src/boards/heltec_t1/board.h and src/boards/heltec_t096/board.h, both: USB_DESC_VID 0x239A,
/// USB_DESC_UF2_PID 0x0071, USB_DESC_CDC_ONLY_PID 0x0071. (T1 UF2_BOARD_ID "Heltec-T1"; T096
/// UF2_BOARD_ID "Heltec-T096-v1".)
const HELTEC_OTAFIX_BOOTLOADER: UsbFilter = id(0x239A, 0x0071);
/// RAK3401 with the OTAFIX bootloader, UF2 mode (drive and CDC).
/// Source: OTAFIX tag 0.9.2-OTAFIX2.3-BP1.4 src/boards/wiscore_rak3401/board.h USB_DESC_UF2_PID
/// 0x0029.
const RAK_OTAFIX_BOOTLOADER: UsbFilter = id(0x239A, 0x0029);
/// RAK3401 with the OTAFIX bootloader, serial-only mode (CDC, no drive): what a 1200-baud touch
/// of an Arduino-core app (stock MeshCore, 239a:8029) gives.
/// Source: same board.h, USB_DESC_CDC_ONLY_PID 0x002A; the RAK4631 the same
/// (OTAFIX src/boards/wiscore_rak4631_board/board.h 0x0029 / 0x002A).
const RAK_OTAFIX_SERIAL_ONLY: UsbFilter = id(0x239A, 0x002A);
/// Seeed T1000-E bootloader, both modes.
/// Source: OTAFIX src/boards/t1000_e/board.h USB_DESC_VID 0x2886, UF2 and CDC_ONLY PID 0x0057.
const T1000E_BOOTLOADER: UsbFilter = id(0x2886, 0x0057);
/// Seeed SenseCAP Solar Node P1 bootloader, both modes: the XIAO's id. Some units ship with the
/// plain XIAO bootloader.
/// Source: OTAFIX src/boards/sensecap_solar_p1/board.h (0x2886, 0x0044).
const SOLAR_BOOTLOADER: UsbFilter = id(0x2886, 0x0044);
/// Heltec T114 with the OTAFIX bootloader, both modes: the T1's and T096's id.
/// Source: OTAFIX src/boards/heltec_t114/board.h (0x239A, 0x0071).
const T114_BOOTLOADER: UsbFilter = id(0x239A, 0x0071);
/// Seeed Wio Tracker L1 bootloader, both modes.
/// Source: OTAFIX src/boards/wio_tracker_l1/board.h (0x2886, 0x1667).
const WIO_L1_BOOTLOADER: UsbFilter = id(0x2886, 0x1667);
/// RAK WisMesh Tag, UF2 mode. A factory Tag carries the RAK4631's bootloader, with the same ids.
/// Source: OTAFIX src/boards/wismesh_tag/board.h USB_DESC_UF2_PID 0x0029.
const TAG_BOOTLOADER: UsbFilter = id(0x239A, 0x0029);
/// RAK WisMesh Tag, serial-only mode. Source: same board.h, USB_DESC_CDC_ONLY_PID 0x002A.
const TAG_SERIAL_ONLY: UsbFilter = id(0x239A, 0x002A);
/// Elecrow ThinkNode M3 with the OTAFIX bootloader, both modes.
/// Source: OTAFIX src/boards/thinknode_m3/board.h (0x239A, 0x00DA).
const M3_BOOTLOADER: UsbFilter = id(0x239A, 0x00DA);
/// Elecrow ThinkNode M1 with the OTAFIX bootloader, both modes: the M3's id.
/// Source: OTAFIX src/boards/thinknode_m1/board.h (0x239A, 0x00DA).
const M1_BOOTLOADER: UsbFilter = id(0x239A, 0x00DA);
/// LilyGo T-Echo Lite with its stock bootloader, both modes: the ThinkNodes' id.
/// Source: the bootloader UF2 in LilyGo's T-Echo-Lite repository.
const TECHO_LITE_BOOTLOADER: UsbFilter = id(0x239A, 0x00DA);

/// An nRF52840 board's ports: EmberMesh's app and maint ids, and its bootloader's. A stock app's
/// own ids are not listed.
const fn nrf52_ports(
    bootloader: &'static [UsbFilter],
    serial_only: &'static [UsbFilter],
) -> BoardPorts {
    BoardPorts {
        app: NRF_APP,
        bootloader,
        serial_only,
        maint: NRF_MAINT,
    }
}

/// The RAK3401's and the RAK4631's (WisBlock core): one bootloader identity.
const RAK_PORTS: BoardPorts = nrf52_ports(
    &[
        RAK_OTAFIX_BOOTLOADER,
        RAK_OTAFIX_SERIAL_ONLY,
        ADAFRUIT_VENDOR,
    ],
    &[RAK_OTAFIX_SERIAL_ONLY],
);

const NO_PORTS: BoardPorts = BoardPorts {
    app: &[],
    bootloader: &[],
    serial_only: &[],
    maint: &[],
};

/// An ESP32-S3 port has the same id in the app and in ROM download mode.
const fn esp_ports(ids: &'static [UsbFilter]) -> BoardPorts {
    BoardPorts {
        app: ids,
        bootloader: ids,
        ..NO_PORTS
    }
}

// The ids are the ones `board_usb` gives (the chip's own USB-Serial-JTAG, or the CP2102 bridge).
const JTAG_FILTERS: &[UsbFilter] = &[id(JTAG[0].0, JTAG[0].1)];
const CP210X_FILTERS: &[UsbFilter] = &[id(CP210X[0].0, CP210X[0].1)];
const ESP_JTAG: BoardPorts = esp_ports(JTAG_FILTERS);
const ESP_CP2102: BoardPorts = esp_ports(CP210X_FILTERS);

// ---- texts ----

const PA_ANTENNA: &str = "Attach an antenna before you power the board. It has a power amplifier, which can be damaged without one.";

/// For a board whose unused screen shows nothing.
const SCREEN_DARK: &str =
    "EmberMesh does not support this board's screen yet, so it stays dark. That is not a fault.";
/// For a board whose unused screen may still show what the firmware before drew.
const SCREEN_DARK_OR_OLD: &str = "EmberMesh does not support this board's screen yet. It stays dark, or keeps an old picture until the board is fully powered off. That is not a fault.";

/// A page with a name and ports, and nothing else to say.
const fn plain(title: &'static str, maker: &'static str, ports: BoardPorts) -> BoardPage {
    BoardPage {
        title,
        maker,
        aliases: "",
        check: None,
        antenna: None,
        screen: None,
        connect: None,
        download_mode: None,
        ports,
        hints: None,
        otafix_tested: false,
        gdfu_tested: false,
        shared_warning: None,
    }
}

/// The hints of a board with a reset button.
const fn button(
    reset: &'static str,
    ble_name: &'static str,
    drive: &'static str,
) -> BootloaderHints {
    BootloaderHints {
        reset: Some(reset),
        enter: None,
        restart: None,
        ble_name: Some(ble_name),
        drive: Some(drive),
        stock_drive: None,
        unknown_id_note: None,
    }
}

// ---- the pages ----

/// Every board of [`em_flashrules::BOARDS`], by canonical name (a test keeps the two equal).
///
/// Hint sources: github.com/oltaco/Adafruit_nRF52_Bootloader_OTAFIX, tag 0.9.2-OTAFIX2.3-BP1.4:
/// the Bluetooth names are README.md's "BLE advertising names" table, the drive names each
/// bootloader's board.h UF2_VOLUME_LABEL.
pub const PAGES: &[(&str, BoardPage)] = &[
    (
        "xiao-nrf52840",
        BoardPage {
            // Drive: Adafruit_nRF52_Bootloader src/boards/xiao_nrf52840_ble/board.h "XIAO-BOOT"
            // (the Sense build's is "XIAO-SENSE").
            hints: Some(button(
                "the XIAO's tiny reset button beside the USB-C connector",
                "XIAO_DFU",
                "XIAO-BOOT",
            )),
            otafix_tested: true,
            // The Sense build at 915 MHz, over an older GDFU. The radio update passed on the same
            // radio code before its release.
            gdfu_tested: true,
            shared_warning: Some(
                "A SenseCAP Solar Node P1 can have this same bootloader, and a XIAO image on a Solar Node drives the wrong pins. If a XIAO nRF52840 is what is attached, carry on.",
            ),
            ..plain(
                "Seeed XIAO nRF52840",
                "Seeed",
                nrf52_ports(&[XIAO_BOOTLOADER, XIAO_SENSE_BOOTLOADER], &[]),
            )
        },
    ),
    (
        "heltec-t1",
        BoardPage {
            // Its reset is a double-click of the power button (docs/flashing.md, "Double-tap").
            // Drive: OTAFIX src/boards/heltec_t1/board.h "HeltecT1".
            hints: Some(button("the T1's power button", "T1_DFU", "HeltecT1")),
            otafix_tested: true,
            ..plain(
                "Heltec Mesh Node T1",
                "Heltec",
                nrf52_ports(&[HELTEC_OTAFIX_BOOTLOADER, ADAFRUIT_VENDOR], &[]),
            )
        },
    ),
    (
        "rak3401-1w",
        BoardPage {
            // Drive: OTAFIX src/boards/wiscore_rak3401/board.h "RAK3401". RAK's stock bootloader
            // 0.4.3 (Board-ID WisBlock-RAK4631-Board) names its drive "RAK4631" (seen on a new
            // RAK3401 bench unit).
            hints: Some(BootloaderHints {
                stock_drive: Some("RAK4631"),
                ..button(
                    "the reset button on the WisBlock base board",
                    "3401_DFU",
                    "RAK3401",
                )
            }),
            otafix_tested: true,
            ..plain("RAK3401 + RAK13302 1 W", "RAKwireless", RAK_PORTS)
        },
    ),
    (
        "lilygo-techo",
        BoardPage {
            // Drive: lyusupov/Adafruit_nRF52_Bootloader src/boards/lilygo_techo/board.h
            // "TECHOBOOT".
            hints: Some(button("the T-Echo's reset button", "LGTE_DFU", "TECHOBOOT")),
            otafix_tested: true,
            ..plain(
                "LilyGo T-Echo",
                "LilyGo",
                nrf52_ports(&[TECHO_BOOTLOADER, TECHO_SERIAL_ONLY], &[TECHO_SERIAL_ONLY]),
            )
        },
    ),
    // nRF54L15 boards talk SWD over WebUSB, not Web Serial, so they have no serial filters.
    (
        "xiao-nrf54l15",
        plain("Seeed XIAO nRF54L15", "Seeed", NO_PORTS),
    ),
    (
        "ablabs-xiao-nrf54l15-lr2021",
        plain("ABLabs LR2021 + XIAO nRF54L15", "ABLabs", NO_PORTS),
    ),
    (
        "xiao-esp32s3",
        plain("Seeed XIAO ESP32-S3", "Seeed", ESP_JTAG),
    ),
    (
        "rak3112",
        plain("RAK3112 (WisBlock)", "RAKwireless", ESP_JTAG),
    ),
    (
        "rak4631",
        BoardPage {
            // The reset button is on the WisBlock base board.
            // Drive: OTAFIX src/boards/wiscore_rak4631_board/board.h "RAK4631".
            hints: Some(button(
                "the reset button on the WisBlock base board",
                "4631_DFU",
                "RAK4631",
            )),
            shared_warning: Some(
                "A factory RAK WisMesh Tag has this same bootloader, so the flasher cannot tell a RAK4631 from a Tag. Make sure the board you picked really is the one attached. Never install a RAK4631 image on a Tag.",
            ),
            ..plain("RAK4631 (WisBlock)", "RAKwireless", RAK_PORTS)
        },
    ),
    ("lilygo-tdeck", plain("LilyGo T-Deck", "LilyGo", ESP_JTAG)),
    (
        "heltec-t096",
        BoardPage {
            // Its reset control is not confirmed, so the hint is generic.
            // Drive: OTAFIX src/boards/heltec_t096/board.h "HeltecT096".
            hints: Some(button("the T096's reset button", "T096_DFU", "HeltecT096")),
            ..plain(
                "Heltec Mesh Node T096",
                "Heltec",
                nrf52_ports(&[HELTEC_OTAFIX_BOOTLOADER, ADAFRUIT_VENDOR], &[]),
            )
        },
    ),
    (
        "heltec-v3",
        BoardPage {
            aliases: "hv3 v3 cp2102",
            check: Some(
                "A LilyGo T-Beam Supreme has the same chip, so the flasher cannot tell the two apart unless EmberMesh is on it. Make sure this is a Heltec V3, not a V4 either.",
            ),
            connect: Some(
                "The V3 shows up in the browser's list as CP2102 USB to UART Bridge. If it is not there, install the CP210x driver from Silicon Labs (some Windows and macOS systems need it). Unplug other devices with the same name.",
            ),
            screen: Some(SCREEN_DARK),
            ..plain("Heltec WiFi LoRa 32 V3", "Heltec", ESP_CP2102)
        },
    ),
    (
        "heltec-v4",
        BoardPage {
            aliases: "hv4 v4 v4.2 v4.3",
            check: Some(
                "The V4 (2 MB PSRAM) and the V4-R8 (8 MB PSRAM) look alike but are wired differently: on the R8, GPIO33 to GPIO37 belong to its PSRAM. Make sure this is the V4, not the V4-R8.",
            ),
            antenna: Some(PA_ANTENNA),
            screen: Some(SCREEN_DARK),
            ..plain("Heltec WiFi LoRa 32 V4", "Heltec", ESP_JTAG)
        },
    ),
    (
        "heltec-v4r8",
        BoardPage {
            aliases: "hv4r8 v4r8 v4 r8",
            check: Some(
                "The V4-R8 (8 MB PSRAM) and the V4 (2 MB PSRAM) look alike but are wired differently: on the R8, GPIO33 to GPIO37 belong to its PSRAM. Make sure this is the V4-R8, not the V4.",
            ),
            antenna: Some(PA_ANTENNA),
            screen: Some(SCREEN_DARK),
            ..plain("Heltec WiFi LoRa 32 V4-R8", "Heltec", ESP_JTAG)
        },
    ),
    (
        "seeed-t1000e",
        BoardPage {
            // No reset button. The flasher's 1200-baud touch is the way in; the button often
            // takes several tries (docs/flashing.md, "Seeed T1000-E"). The button sequence and
            // the forced restart are Seeed's: wiki.seeedstudio.com/sensecap_t1000_e and
            // .../sensecap_t1000_e_meshcore. It has a battery, so unplugging may not restart it.
            // Drive: OTAFIX src/boards/t1000_e/board.h "T1000-E".
            hints: Some(BootloaderHints {
                reset: None,
                enter: Some(
                    "Press and hold the T1000-E's button, then quickly connect the charging cable twice, until the green LED stays solid (this can take several tries; the drive takes 10 to 15 seconds to appear)",
                ),
                restart: Some(
                    "Unplug the cable, press and hold the T1000-E's button, then connect the cable again; it has a battery, so unplugging alone may not restart it",
                ),
                ble_name: Some("T1KE_DFU"),
                drive: Some("T1000-E"),
                stock_drive: None,
                unknown_id_note: None,
            }),
            ..plain(
                "Seeed T1000-E",
                "Seeed",
                nrf52_ports(&[T1000E_BOOTLOADER], &[]),
            )
        },
    ),
    (
        "lilygo-tbeam-1w",
        BoardPage {
            aliases: "tbeam1w tbeam t-beam-1w",
            check: Some(
                "The Heltec V4-R8, Station G2, T-Deck and RAK3112 have the same chip, flash and PSRAM, so the flasher cannot tell them apart unless EmberMesh is on them. Make sure this is a T-Beam 1W.",
            ),
            antenna: Some(PA_ANTENNA),
            connect: Some(
                "With other firmware on it, the board may not show up in the browser's list: hold BOOT, press and release RST, then release BOOT. If it does not start after an action, press RST.",
            ),
            download_mode: Some("hold BOOT, press and release RST, then release BOOT"),
            screen: Some(SCREEN_DARK_OR_OLD),
            ..plain("LilyGo T-Beam 1W", "LilyGo", ESP_JTAG)
        },
    ),
    (
        "seeed-sensecap-solar",
        BoardPage {
            // Drive: OTAFIX src/boards/sensecap_solar_p1/board.h "SENSECAP"; a unit shipped with
            // the XIAO bootloader shows "XIAO-BOOT".
            hints: Some(BootloaderHints {
                stock_drive: Some("XIAO-BOOT"),
                ..button("the Solar Node's reset button", "SCAP_DFU", "SENSECAP")
            }),
            shared_warning: Some(
                "This bootloader is the XIAO nRF52840's, so the flasher cannot tell which of the two is attached. Make sure the board you picked really is a SenseCAP Solar Node P1: its image on a XIAO drives the pin of the XIAO's button.",
            ),
            ..plain(
                "Seeed SenseCAP Solar Node P1",
                "Seeed",
                nrf52_ports(&[SOLAR_BOOTLOADER], &[]),
            )
        },
    ),
    (
        "heltec-t114",
        BoardPage {
            // Drive: OTAFIX src/boards/heltec_t114/board.h "HT-n5262".
            hints: Some(button("the T114's reset button", "T114_DFU", "HT-n5262")),
            screen: Some(SCREEN_DARK),
            // The vendor filter: MeshCore's board file also lists 239a:0029 and 239a:002a.
            ..plain(
                "Heltec Mesh Node T114",
                "Heltec",
                nrf52_ports(&[T114_BOOTLOADER, ADAFRUIT_VENDOR], &[]),
            )
        },
    ),
    (
        "seeed-wio-tracker-l1",
        BoardPage {
            // Drive: OTAFIX src/boards/wio_tracker_l1/board.h "TRACKER L1".
            hints: Some(button(
                "the Wio Tracker's reset button",
                "WTL1_DFU",
                "TRACKER L1",
            )),
            shared_warning: Some(
                "The Wio Tracker L1 1W is a different product and is not supported. Its stock bootloader looks the same, so the flasher cannot tell them apart. Do not go on with an L1 1W: its radio power and RF switch are wired differently.",
            ),
            screen: Some(SCREEN_DARK_OR_OLD),
            ..plain(
                "Seeed Wio Tracker L1",
                "Seeed",
                nrf52_ports(&[WIO_L1_BOOTLOADER], &[]),
            )
        },
    ),
    (
        "rak-wismesh-tag",
        BoardPage {
            // A double press of the button on its back opens the bootloader (the seller's page
            // and a RAK forum thread, not RAK's own documentation).
            // Drive: OTAFIX src/boards/wismesh_tag/board.h "RAK4631" (the factory bootloader's
            // too).
            hints: Some(button(
                "the button on the Tag's back",
                "RTAG_DFU",
                "RAK4631",
            )),
            shared_warning: Some(
                "This bootloader does not identify itself as a WisMesh Tag. A factory Tag has the RAK4631's bootloader, so the flasher cannot tell the two apart. Make sure the board you picked really is the one attached: a WisMesh Tag.",
            ),
            ..plain(
                "RAK WisMesh Tag",
                "RAKwireless",
                nrf52_ports(
                    &[TAG_BOOTLOADER, TAG_SERIAL_ONLY, ADAFRUIT_VENDOR],
                    &[TAG_SERIAL_ONLY],
                ),
            )
        },
    ),
    (
        "station-g2",
        BoardPage {
            aliases: "g2 bq unit engineering",
            check: Some(
                "The Heltec V4-R8, T-Beam 1W, T-Deck and RAK3112 have the same chip, flash and PSRAM, so the flasher cannot tell them apart unless EmberMesh is on them. Make sure this is a Station G2.",
            ),
            antenna: Some(
                "Attach an antenna before you power the board. Its power amplifier can be damaged without one: even set tx 7, where it starts, is about 27 dBm out.",
            ),
            connect: Some(
                "If the board does not connect, hold BOOT, press RESET, then release BOOT. If it does not start after an action, press RESET.",
            ),
            download_mode: Some("hold BOOT, press RESET, then release BOOT"),
            screen: Some(SCREEN_DARK_OR_OLD),
            ..plain("B&Q Station G2", "B&Q Consulting", ESP_JTAG)
        },
    ),
    (
        "lilygo-tbeam-supreme",
        BoardPage {
            aliases: "tbeams3 tbeam s3 t-beam-supreme",
            check: Some(
                "Only the version with the SX1262 radio is supported, not the LR1121. A Heltec V3 has the same chip, so the flasher cannot tell the two apart unless EmberMesh is on it. Make sure this is a T-Beam Supreme with an SX1262.",
            ),
            connect: Some(
                "If the board does not connect, hold BOOT, press RESET, then release BOOT. If it does not start after an action, press RESET.",
            ),
            download_mode: Some("hold BOOT, press RESET, then release BOOT"),
            screen: Some(SCREEN_DARK_OR_OLD),
            ..plain("LilyGo T-Beam Supreme (SX1262)", "LilyGo", ESP_JTAG)
        },
    ),
    (
        "elecrow-thinknode-m3",
        BoardPage {
            // One button (the user button), no reset button we know of. The button times are
            // Elecrow's wiki instructions for the stock firmware, not tested (docs/flashing.md,
            // "Elecrow ThinkNode M3"). It has a battery.
            // Drive: OTAFIX src/boards/thinknode_m3/board.h "ThinkNodeM3"; the stock
            // bootloader's is "ELECROWBOOT" (Elecrow wiki), and its Board-ID is not known.
            hints: Some(BootloaderHints {
                reset: None,
                enter: Some(
                    "Press and hold the M3's button for about 20 seconds, until its drive appears (Elecrow's instructions for the stock firmware; we have not tested them)",
                ),
                restart: Some(
                    "Press and hold the M3's button for about 10 seconds; it has a battery, so unplugging alone may not restart it",
                ),
                ble_name: Some("TNM3_DFU"),
                drive: Some("ThinkNodeM3"),
                stock_drive: Some("ELECROWBOOT"),
                unknown_id_note: Some(
                    "Elecrow's stock bootloader shows a drive named ELECROWBOOT, and its ID is not published. If that is the drive you see, this is expected: please send us its INFO_UF2.TXT with your report.",
                ),
            }),
            ..plain(
                "Elecrow ThinkNode M3",
                "Elecrow",
                nrf52_ports(&[M3_BOOTLOADER, ADAFRUIT_VENDOR], &[]),
            )
        },
    ),
    (
        "elecrow-thinknode-m1",
        BoardPage {
            // Drive: OTAFIX src/boards/thinknode_m1/board.h "ThinkNodeM1"; the stock bootloader's
            // is "ELECROWBOOT", the M3's label too, and its Board-ID is not known.
            hints: Some(BootloaderHints {
                stock_drive: Some("ELECROWBOOT"),
                unknown_id_note: Some(
                    "Elecrow's stock bootloader shows a drive named ELECROWBOOT, on the ThinkNode M1 and the M3 alike, and its ID is not published. If that is the drive you see, this is expected: make sure the board is a ThinkNode M1, and please send us its INFO_UF2.TXT with your report.",
                ),
                ..button("the ThinkNode M1's reset button", "TNM1_DFU", "ThinkNodeM1")
            }),
            ..plain(
                "Elecrow ThinkNode M1",
                "Elecrow",
                nrf52_ports(&[M1_BOOTLOADER, ADAFRUIT_VENDOR], &[]),
            )
        },
    ),
    (
        "lilygo-techo-lite",
        BoardPage {
            // Its stock bootloader's names: OTAFIX has no build for this board, and the T-Echo's
            // is not for it.
            // Drive: the bootloader UF2 in LilyGo's T-Echo-Lite repository.
            hints: Some(button(
                "the T-Echo Lite's RST button",
                "AdaDFU",
                "NRF52BOOT",
            )),
            ..plain(
                "LilyGo T-Echo Lite",
                "LilyGo",
                nrf52_ports(&[TECHO_LITE_BOOTLOADER], &[]),
            )
        },
    ),
];

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use em_backup::drive::parse_boot_info;
    use em_flashrules::{BOARDS, Chip};

    use super::*;
    use crate::board_usb;

    fn info(model: &str, board_id: &str) -> BootInfo {
        BootInfo {
            version: "UF2 Bootloader 0.9.2".into(),
            model: model.into(),
            board_id: board_id.into(),
            softdevice: None,
        }
    }

    #[test]
    fn gdfu_is_tested_on_the_xiao_only() {
        let tested: Vec<&str> = PAGES
            .iter()
            .filter(|(_, p)| p.gdfu_tested)
            .map(|(name, _)| *name)
            .collect();
        assert_eq!(tested, ["xiao-nrf52840"]);
    }

    #[test]
    fn these_boards_have_a_screen_that_is_not_driven() {
        let with = |text: &str| -> Vec<&str> {
            PAGES
                .iter()
                .filter(|(_, p)| p.screen == Some(text))
                .map(|(name, _)| *name)
                .collect()
        };
        assert_eq!(
            with(SCREEN_DARK),
            ["heltec-v3", "heltec-v4", "heltec-v4r8", "heltec-t114"]
        );
        assert_eq!(
            with(SCREEN_DARK_OR_OLD),
            [
                "lilygo-tbeam-1w",
                "seeed-wio-tracker-l1",
                "station-g2",
                "lilygo-tbeam-supreme"
            ]
        );
        assert_eq!(PAGES.iter().filter(|(_, p)| p.screen.is_some()).count(), 8);
    }

    #[test]
    fn every_board_has_a_page_and_no_page_is_left_over() {
        for b in BOARDS {
            assert!(page(b.name).is_some(), "{} has no page", b.name);
        }
        assert_eq!(PAGES.len(), BOARDS.len());
        for name in ["", "no-such-board", "xiao", "XIAO-NRF52840"] {
            assert!(page(name).is_none(), "{name}");
        }
    }

    #[test]
    fn titles_and_makers_are_filled_and_titles_unique() {
        let mut titles = HashSet::new();
        for (name, p) in PAGES {
            assert!(!p.title.trim().is_empty(), "{name}");
            assert!(!p.maker.trim().is_empty(), "{name}");
            assert!(titles.insert(p.title), "{name}: title used twice");
        }
    }

    #[test]
    fn hints_and_ports_follow_the_chip() {
        for b in BOARDS {
            let p = page(b.name).expect("every board has a page");
            match b.chip {
                Chip::Nrf52840 => {
                    assert!(p.hints.is_some(), "{}", b.name);
                    assert!(!p.ports.app.is_empty(), "{}", b.name);
                    assert!(!p.ports.bootloader.is_empty(), "{}", b.name);
                    assert!(!p.ports.maint.is_empty(), "{}", b.name);
                    for id in p.ports.serial_only {
                        assert!(p.ports.bootloader.contains(id), "{}", b.name);
                    }
                    // Some bootloader filter must also match the mode with the UF2 drive (a
                    // vendor-only filter counts).
                    assert!(
                        p.ports
                            .bootloader
                            .iter()
                            .any(|id| !p.ports.serial_only.contains(id)),
                        "{}",
                        b.name
                    );
                }
                Chip::Nrf54l15 => {
                    assert!(p.hints.is_none(), "{}", b.name);
                    assert_eq!(p.ports, BoardPorts::default(), "{}", b.name);
                }
                Chip::Esp32s3 => {
                    assert!(p.hints.is_none(), "{}", b.name);
                    let ids: Vec<_> = board_usb(b.name)
                        .ids
                        .iter()
                        .map(|&(vid, pid)| id(vid, pid))
                        .collect();
                    assert!(!ids.is_empty(), "{}", b.name);
                    assert_eq!(p.ports.app, ids, "{}", b.name);
                    assert_eq!(p.ports.bootloader, ids, "{}", b.name);
                    assert!(p.ports.serial_only.is_empty(), "{}", b.name);
                    assert!(p.ports.maint.is_empty(), "{}", b.name);
                }
            }
        }
    }

    /// ESP32-S3 boards whose images carry no marker: the flasher cannot tell from EmberMesh on a
    /// node that it is one of these. Do not add a new board here: give it a marker and declare
    /// its PSRAM.
    const UNMARKED: &[&str] = &[
        // Its images carry no marker; its PSRAM is declared.
        "xiao-esp32s3",
        // No marker either, and the PSRAM of its module is not confirmed, so none is declared.
        "rak3112",
    ];

    /// Marked ESP32-S3 boards that share flash size and PSRAM with another board and have no
    /// `check` text. Do not add a new board here: write its text.
    const NO_CHECK_TEXT: &[&str] = &[
        // No text has been written for it, though the T-Beam 1W's and the Station G2's name it.
        "lilygo-tdeck",
    ];

    fn esp_boards() -> impl Iterator<Item = &'static em_flashrules::BoardSpec> {
        BOARDS.iter().filter(|b| b.chip == Chip::Esp32s3)
    }

    #[test]
    fn a_new_esp_board_has_a_marker_and_a_declared_psram() {
        for b in esp_boards() {
            if UNMARKED.contains(&b.name) {
                assert!(b.marker_prefix.is_none(), "{}: not an exception", b.name);
            } else {
                assert!(b.marker_prefix.is_some(), "{} has no marker", b.name);
                assert!(
                    board_usb(b.name).embedded_psram.is_some(),
                    "{} declares no PSRAM",
                    b.name
                );
            }
        }
        for name in UNMARKED {
            assert!(esp_boards().any(|b| b.name == *name), "{name}");
        }
    }

    #[test]
    fn esp_boards_that_look_alike_say_what_to_check() {
        for b in esp_boards().filter(|b| !UNMARKED.contains(&b.name)) {
            let psram = board_usb(b.name).embedded_psram;
            let has_twin = esp_boards().any(|o| {
                o.name != b.name
                    && o.flash_size == b.flash_size
                    && board_usb(o.name).embedded_psram == psram
            });
            let check = page(b.name).expect("every board has a page").check;
            if NO_CHECK_TEXT.contains(&b.name) {
                assert!(has_twin && check.is_none(), "{}: not an exception", b.name);
            } else if has_twin {
                assert!(
                    check.is_some_and(|t| !t.trim().is_empty()),
                    "{} looks like another board and has no check text",
                    b.name
                );
            }
        }
        for name in NO_CHECK_TEXT {
            assert!(esp_boards().any(|b| b.name == *name), "{name}");
        }
    }

    #[test]
    fn a_board_without_a_reset_button_says_how_to_enter_and_restart() {
        let mut without = Vec::new();
        for (name, p) in PAGES {
            let Some(h) = p.hints else { continue };
            assert_eq!(h.reset.is_none(), h.enter.is_some(), "{name}");
            assert_eq!(h.reset.is_none(), h.restart.is_some(), "{name}");
            for phrase in [h.enter, h.restart].into_iter().flatten() {
                assert!(!phrase.ends_with('.'), "{name}");
            }
            if let Some(restart) = h.restart {
                assert!(!restart.contains(['(', ')']), "{name}");
            }
            if h.reset.is_none() {
                without.push(*name);
            }
        }
        assert_eq!(without, ["seeed-t1000e", "elecrow-thinknode-m3"]);
    }

    #[test]
    fn every_board_em_backup_warns_about_has_web_words() {
        let drives = [
            info("", ""),
            info("WisBlock RAK4631", "WisBlock-RAK4631-Board"),
        ];
        let mut warned = HashSet::new();
        for b in BOARDS {
            let p = page(b.name).expect("every board has a page");
            for d in &drives {
                if em_backup::drive::shared_bootloader_warning(b.name, d).is_some() {
                    assert!(p.shared_warning.is_some(), "{}", b.name);
                    warned.insert(b.name);
                }
            }
            // Words that em-backup's rule never shows are a mistake too.
            assert_eq!(p.shared_warning.is_some(), warned.contains(b.name));
        }
    }

    #[test]
    fn the_shared_warning_follows_em_backup() {
        let xiao = parse_boot_info("UF2 Bootloader 0.9.2\nBoard-ID: nRF52840-SeeedXiao-v1\n")
            .expect("a valid INFO_UF2.TXT");
        let solar = info("Seeed Solar Node P1", "nRF52840-SeeedSenseCAPSolarP1-v1");
        for board in ["xiao-nrf52840", "seeed-sensecap-solar"] {
            let p = page(board).expect("every board has a page");
            assert_eq!(shared_bootloader_warning(board, &xiao), p.shared_warning);
            assert_eq!(shared_bootloader_warning(board, &solar), None);
        }
        assert_eq!(shared_bootloader_warning("heltec-t1", &xiao), None);
        assert_eq!(shared_bootloader_warning("no-such-board", &xiao), None);
    }
}
