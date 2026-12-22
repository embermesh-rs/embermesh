//! Heltec WiFi LoRa 32 V3 (ESP32-S3FN8: 8 MB flash in the package, no PSRAM; SX1262 without a
//! FEM; the USB connector goes through a CP2102 to UART0). Headless: the OLED, its Vext rail and
//! the GPS header are left alone.
//!
//! Sources: ZephCore `boards/esp32/heltec_wifi_lora32_v3` (`board.overlay`, `board.conf`) on
//! top of Zephyr's upstream V3 board, and upstream MeshCore `variants/heltec_v3`
//! (`platformio.ini`, `HeltecV3Board.h`):
//!
//! | function | GPIO |
//! |---|---|
//! | LoRa SPI2 (8 MHz) | SCK 9, MOSI 10, MISO 11 |
//! | NSS / NRESET / BUSY / DIO1 | 8 / 12 / 13 / 14 (DIO1 pulled down; DIO2 drives the RF switch) |
//! | wired link (CP2102) | UART0: TX 43, RX 44, 115200 baud |
//! | LED (white) | 35, active high: the TX LED (MeshCore `P_LORA_TX_LED=35`) |
//! | user button (PRG) | 0, active low (an RTC GPIO: wakes from deep sleep) |
//! | never driven | Vext 36, OLED 17/18/21, GPS 26/47/48 |
//! | battery | GPIO1 = ADC1 channel 0, 100k/390k divider; GPIO37 switches it, polarity probed at boot (`chip::battery`; ADC1 is borrowed from the entropy source per reading) |
//!
//! The SX1262 runs a 1.8 V TCXO on DIO3, its DC-DC regulator, boosted RX gain and a 140 mA
//! current limit (MeshCore `SX126X_CURRENT_LIMIT=140`), all of which the radio driver applies to
//! every SX1262, as it does the 0x8B5 receive patch. TX power: the chip's 22 dBm at most (no
//! FEM), ZephCore's default.
//!
//! The image halts at boot on a chip with octal PSRAM (`chip::efuse`): on a V4-R8 GPIO35 to
//! GPIO37 are its PSRAM bus.

use em_radio::{LoraChipKind, LoraHwCaps, PaMode, Tcxo};
use embermesh::ext::battery_curve::OCV_GENERIC;
use esp_hal::gpio::{Level, Output, OutputConfig};
use heapless::Vec;

use crate::board::{
    BoardDef, BoardParts, BoardSpec, Leds, LoraPins, Uart0Pins, set_leds_active_high,
};
use crate::chip::battery::BatteryHw;
use crate::chip::{ChipParts, chip_parts};
use crate::pure::board_hw::HeltecVariant;
use crate::pure::partition::{HELTEC_V3_BONDS, HELTEC_V3_LFS, HELTEC_V3_OTA};

/// The Heltec WiFi LoRa 32 V3.
#[derive(Debug)]
pub struct HeltecV3;

/// The board's facts shared with the host tests.
const VARIANT: HeltecVariant = HeltecVariant::V3;

/// The SX1262's NRESET.
// UNCERTAIN: upstream MeshCore's V3 leaves the radio's reset unconnected (`P_LORA_RESET=
// RADIOLIB_NC`); ZephCore's V3 overlay, Meshtastic and Heltec's Arduino variant drive GPIO12. This
// firmware drives it, as ZephCore does.
const LORA_NRESET_GPIO: u8 = 12;

/// The TCXO's start-up time, microseconds.
// UNCERTAIN: neither ZephCore's V3 overlay nor MeshCore's V3 variant states it; 5 ms is the V4's
// (`tcxo-power-startup-delay-ms = <5>`, the same radio circuit) and the RAK3112's.
const TCXO_STARTUP_US: u32 = 5_000;

/// The board's description.
pub const SPEC: BoardSpec = BoardSpec {
    name: "heltec_v3",
    board_name: embermesh::ota_image::BOARD_HELTEC_V3,
    // ZephCore `CONFIG_ZEPHCORE_BOARD_NAME`, MeshCore `HeltecV3Board::getManufacturerName`.
    manufacturer: "Heltec V3",
    lora: LoraHwCaps {
        chip: LoraChipKind::Sx1262,
        // SX126X_DIO3_TCXO_VOLTAGE=1.8.
        tcxo: Some(Tcxo {
            mv: 1800,
            startup_us: TCXO_STARTUP_US,
        }),
        // SX126X_DIO2_AS_RF_SWITCH=true.
        dio2_rf_switch: true,
        rx_tx_enable_pins: false,
        max_power_dbm: VARIANT.max_tx_dbm(),
        regulator_dcdc: true,
        pa_mode: PaMode::Table,
    },
    radio_led: true,
    hb_led: false,
    leds_active_high: true,
    battery_full_mv: OCV_GENERIC[0],
    wake_button: Some(0),
    flash_size: 0x80_0000,
    // The V3's own 8 MB partition table (`partitions/heltec_v3.csv`): the bond store and /lfs
    // where ZephCore's V3 keeps them, at the top of the flash.
    bonds: HELTEC_V3_BONDS,
    lfs: HELTEC_V3_LFS,
    ota: Some(HELTEC_V3_OTA),
    lora_nreset: LORA_NRESET_GPIO,
    // No rail of its own is switched: power-off only holds the LoRa NRESET low.
    off_pins: &[],
    default_tx_dbm: VARIANT.default_tx_dbm(),
    rx_boost_default: true,
    psram: VARIANT.psram(),
    wired: VARIANT.wired(),
    marker: Some(VARIANT.names()),
    efuse_guard: true,
    battery: Some(VARIANT.battery()),
    fan: None,
};

// No FEM: the chip's own 22 dBm, ZephCore's default.
const _: () = assert!(SPEC.lora.max_power_dbm == 22);
const _: () = assert!(SPEC.default_tx_dbm.is_none());

impl BoardDef for HeltecV3 {
    const SPEC: BoardSpec = SPEC;

    fn take(p: esp_hal::peripherals::Peripherals) -> (BoardParts, ChipParts) {
        set_leds_active_high(SPEC.leds_active_high);
        // The TX LED off (active high).
        let radio = Output::new(p.GPIO35, Level::Low, OutputConfig::default());
        let lora = LoraPins {
            spi: p.SPI2,
            sck: p.GPIO9.into(),
            miso: p.GPIO11.into(),
            mosi: p.GPIO10.into(),
            nss: p.GPIO8.into(),
            reset: p.GPIO12.into(),
            busy: p.GPIO13.into(),
            dio1: p.GPIO14.into(),
            rx_en: None,
            tx_en: None,
            lna_bypass: None,
        };
        let board = BoardParts {
            spec: &SPEC,
            lora,
            leds: Leds {
                heartbeat: None,
                radio: Some(radio),
            },
            wake: Some(p.GPIO0.into()),
            parked: Vec::new(),
            // The CP2102's UART: the wired link.
            uart0_pins: Some(Uart0Pins {
                tx: p.GPIO43.into(),
                rx: p.GPIO44.into(),
            }),
            off_pin: None,
            battery: Some(BatteryHw::new(p.GPIO1, Some(p.GPIO37.into()))),
            #[cfg(feature = "pa-fan")]
            fan: None,
            // GPIO43 and GPIO44 are the wired link: no RS-232 bridge on this board.
            #[cfg(feature = "rs232-bridge")]
            bridge_uart: None,
        };
        (board, chip_parts!(p))
    }
}
