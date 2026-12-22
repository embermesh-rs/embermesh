//! B&Q Station G2 (ESP32-S3: 16 MB flash, 8 MB octal PSRAM; an SX1262 behind a PA; native
//! USB-Serial-JTAG). Headless: the OLED and the GPS connector are left alone.
//!
//! Sources: ZephCore `boards/esp32/station_g2` (`board.overlay`, `board.conf`,
//! `partitions.overlay`), upstream MeshCore `variants/station_g2` (`platformio.ini`,
//! `StationG2Board.h`) and Meshtastic's `station-g2` variant:
//!
//! | function | GPIO |
//! |---|---|
//! | LoRa SPI2 (8 MHz) | SCK 12, MISO 14, MOSI 13 |
//! | NSS / NRESET / BUSY / DIO1 | 11 / 21 / 47 / 48 (DIO1 pulled down; DIO2 drives the RF switch) |
//! | user button | 38, active low, pulled up (not an RTC GPIO: no wake from deep sleep, so a power-off sleeps until reset) |
//! | never driven | OLED I2C 5/6, GPS 7/15, the octal PSRAM 33 to 37 |
//!
//! No LED (MeshCore's `P_LORA_TX_LED=35` is commented out: a PSRAM pad) and no battery (MeshCore
//! reports 0 mV; the board runs from USB-C PD or a DC supply).
//!
//! # TX power (safety)
//!
//! The PA is damaged by more than 19 dBm from the SX1262: [`MAX_TX_DBM`] caps the setting on every
//! path (the stored settings at boot, the CLI, the companion protocol and KISS, and once more in
//! the radio driver). ZephCore does not cap it, so a node upgraded in place may have a higher
//! value stored. A fresh node starts at 7 dBm (about 27 dBm out), as MeshCore; ZephCore's 6.
//!
//! A fresh node also starts with the boosted RX gain off, as the board's maker and MeshCore
//! (`SX126X_RX_BOOSTED_GAIN=0`) ask; ZephCore has it on.
//!
//! The image halts at boot on a chip without octal PSRAM (`chip::efuse`), as the V4-R8's does.

use em_radio::{LoraChipKind, LoraHwCaps, PaMode, Tcxo};
use embermesh::ext::battery_curve::OCV_GENERIC;
use heapless::Vec;

use crate::board::{BoardDef, BoardParts, BoardSpec, Leds, LoraPins, PsramKind, WiredKind};
use crate::chip::{ChipParts, chip_parts};
use crate::pure::board_hw::STATION_G2_NAMES;
use crate::pure::board_hw::station_g2::{DEFAULT_TX_DBM, LORA_NRESET_GPIO, MAX_TX_DBM};
use crate::pure::partition::{RAK3112_BONDS, RAK3112_LFS, RAK3112_OTA};

/// The B&Q Station G2.
#[derive(Debug)]
pub struct StationG2;

/// The board's description.
pub const SPEC: BoardSpec = BoardSpec {
    name: "station_g2",
    board_name: embermesh::ota_image::BOARD_STATION_G2,
    // ZephCore `CONFIG_ZEPHCORE_BOARD_NAME`, MeshCore `StationG2Board::getManufacturerName`.
    manufacturer: "Station G2",
    lora: LoraHwCaps {
        chip: LoraChipKind::Sx1262,
        // `dio3-tcxo-voltage = <SX126X_DIO3_TCXO_1V8>`, `tcxo-power-startup-delay-ms = <10>`.
        tcxo: Some(Tcxo {
            mv: 1800,
            startup_us: 10_000,
        }),
        dio2_rf_switch: true,
        rx_tx_enable_pins: false,
        max_power_dbm: MAX_TX_DBM,
        regulator_dcdc: true,
        // The PA behind the SX1262 needs an evenly stepped drive level, not the bare-chip table.
        pa_mode: PaMode::External,
    },
    radio_led: false,
    hb_led: false,
    leds_active_high: true,
    // No battery: only the reference of the `adc.multiplier` reply, as on the RAK3112.
    battery_full_mv: OCV_GENERIC[0],
    wake_button: None,
    flash_size: 0x100_0000,
    // ZephCore's Station G2 map keeps the bond store and /lfs where the RAK3112's does.
    bonds: RAK3112_BONDS,
    lfs: RAK3112_LFS,
    ota: Some(RAK3112_OTA),
    lora_nreset: LORA_NRESET_GPIO,
    // No rail or PA line is switched: power-off only holds the LoRa NRESET low.
    off_pins: &[],
    default_tx_dbm: Some(DEFAULT_TX_DBM),
    rx_boost_default: false,
    psram: PsramKind::Octal8M,
    wired: WiredKind::UsbJtag,
    marker: Some(&STATION_G2_NAMES),
    efuse_guard: true,
    battery: None,
    fan: None,
};

// The PA's cap and start: fail the build, not the PA.
const _: () = assert!(SPEC.lora.max_power_dbm == 19);
const _: () = assert!(matches!(SPEC.default_tx_dbm, Some(7)));

impl BoardDef for StationG2 {
    const SPEC: BoardSpec = SPEC;

    fn take(p: esp_hal::peripherals::Peripherals) -> (BoardParts, ChipParts) {
        let lora = LoraPins {
            spi: p.SPI2,
            sck: p.GPIO12.into(),
            miso: p.GPIO14.into(),
            mosi: p.GPIO13.into(),
            nss: p.GPIO11.into(),
            reset: p.GPIO21.into(),
            busy: p.GPIO47.into(),
            dio1: p.GPIO48.into(),
            rx_en: None,
            tx_en: None,
            lna_bypass: None,
        };
        let board = BoardParts {
            spec: &SPEC,
            lora,
            leds: Leds {
                heartbeat: None,
                radio: None,
            },
            // Opens the awake window of the light-sleep images; never armed for deep sleep
            // (`wake_button`).
            wake: Some(p.GPIO38.into()),
            parked: Vec::new(),
            uart0_pins: None,
            off_pin: None,
            battery: None,
            #[cfg(feature = "pa-fan")]
            fan: None,
            #[cfg(feature = "rs232-bridge")]
            bridge_uart: None,
        };
        (board, chip_parts!(p))
    }
}
