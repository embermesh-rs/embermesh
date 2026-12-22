//! LilyGo T-Beam Supreme with the SX1262 (ESP32-S3FN8: 8 MB flash in the package; native
//! USB-Serial-JTAG; an AXP2101 power chip). Headless: the OLED, the GPS, the sensors and the SD
//! card are left alone.
//!
//! Sources: upstream MeshCore `variants/lilygo_tbeam_supreme_SX1262` with
//! `src/helpers/esp32/TBeamBoard` (whose header has the pins; `platformio.ini` still lists older
//! ones) and Meshtastic's `tbeam-s3-core` variant. ZephCore does not have this board.
//!
//! | function | GPIO |
//! |---|---|
//! | LoRa SPI2 (8 MHz) | SCK 12, MISO 13, MOSI 11 |
//! | NSS / NRESET / BUSY / DIO1 | 10 / 5 / 4 / 1 (DIO1 pulled down; DIO2 drives the RF switch) |
//! | power chip (AXP2101) | I2C SDA 42, SCL 41, address 0x34 ([`crate::chip::pmu`]) |
//! | radio supply | the power chip's ALDO3: on [`RADIO_POWER_SETTLE_MS`] before the radio is touched; off in deep sleep |
//! | M.2 slot supply | the power chip's DC3, 3.3 V, on (as both references) |
//! | BOOT button | 0, active low (an RTC GPIO: wakes from deep sleep) |
//! | battery | the power chip's own measurement |
//! | never driven | GPS 6/7/8/9, clock chip interrupt 14, OLED I2C 17/18, IMU 33/34, SD and IMU SPI 35/36/37, power chip interrupt 40, SD chip select 47 |
//!
//! No LED on a GPIO: the charge LED belongs to the power chip, which shows the charging on it
//! (MeshCore's `P_LORA_TX_LED=6` is from an older T-Beam; GPIO6 is the GPS's PPS here).
//!
//! The board has 8 MB of quad PSRAM outside the chip. It is not set up, and an octal PSRAM must
//! never be: GPIO35 to GPIO37 are the SD card's and the IMU's bus. The image halts at boot on a
//! chip with octal PSRAM (`chip::efuse`).
//!
//! The version with an LR1121 radio is not supported: the SX1262 driver finds no radio there.
//! So does a board whose power chip does not answer: the radio then has no supply.

use em_radio::{LoraChipKind, LoraHwCaps, PaMode, Tcxo};
use embermesh::ext::battery_curve::OCV_GENERIC;
use esp_hal::delay::Delay;
use esp_hal::gpio::Level;
use heapless::Vec;

use crate::board::{BoardDef, BoardParts, BoardSpec, Leds, LoraPins, PsramKind, WiredKind};
use crate::chip::{ChipParts, chip_parts, pmu};
use crate::pure::board_hw::TBEAM_SUPREME_NAMES;
use crate::pure::board_hw::tbeam_supreme::{
    LORA_MOSI_GPIO, LORA_NRESET_GPIO, LORA_NSS_GPIO, LORA_SCK_GPIO, MAX_TX_DBM,
    RADIO_POWER_SETTLE_MS,
};
use crate::pure::partition::{HELTEC_V3_BONDS, HELTEC_V3_LFS, HELTEC_V3_OTA};

/// The LilyGo T-Beam Supreme (SX1262).
#[derive(Debug)]
pub struct LilygoTbeamSupreme;

/// The board's description.
pub const SPEC: BoardSpec = BoardSpec {
    name: "lilygo_tbeam_supreme",
    board_name: embermesh::ota_image::BOARD_LILYGO_TBEAM_SUPREME,
    // MeshCore `TBeamBoard::getManufacturerName`.
    manufacturer: "LilyGo T-Beam",
    lora: LoraHwCaps {
        chip: LoraChipKind::Sx1262,
        // `SX126X_DIO3_TCXO_VOLTAGE=1.8`; no reference states the start-up time, 5 ms as on the
        // Heltec boards.
        tcxo: Some(Tcxo {
            mv: 1800,
            startup_us: 5_000,
        }),
        dio2_rf_switch: true,
        rx_tx_enable_pins: false,
        max_power_dbm: MAX_TX_DBM,
        regulator_dcdc: true,
        pa_mode: PaMode::Table,
    },
    radio_led: false,
    hb_led: false,
    leds_active_high: true,
    battery_full_mv: OCV_GENERIC[0],
    wake_button: Some(0),
    flash_size: 0x80_0000,
    // The Heltec V3's 8 MB partition table.
    bonds: HELTEC_V3_BONDS,
    lfs: HELTEC_V3_LFS,
    ota: Some(HELTEC_V3_OTA),
    lora_nreset: LORA_NRESET_GPIO,
    // Every line to the radio low, as NRESET, before its supply goes off
    // (`chip::pmu::radio_rail_off`): a high one (NSS idles high) would feed it through its input.
    off_pins: &[
        (LORA_NSS_GPIO, Level::Low),
        (LORA_MOSI_GPIO, Level::Low),
        (LORA_SCK_GPIO, Level::Low),
    ],
    default_tx_dbm: None,
    rx_boost_default: true,
    psram: PsramKind::None,
    wired: WiredKind::UsbJtag,
    marker: Some(&TBEAM_SUPREME_NAMES),
    efuse_guard: true,
    // Not an ADC1 divider: `chip::pmu` reads it.
    battery: None,
    fan: None,
};

// No PA: the chip's own 22 dBm.
const _: () = assert!(SPEC.lora.max_power_dbm == 22);
// Octal PSRAM would drive the SD card's and the IMU's bus.
const _: () = assert!(matches!(SPEC.psram, PsramKind::None));

impl BoardDef for LilygoTbeamSupreme {
    const SPEC: BoardSpec = SPEC;

    fn take(p: esp_hal::peripherals::Peripherals) -> (BoardParts, ChipParts) {
        // The radio's supply first. After an error the radio may have none, and its probe then
        // fails like a missing chip's.
        pmu::init(p.GPIO42.into(), p.GPIO41.into());
        Delay::new().delay_millis(RADIO_POWER_SETTLE_MS);
        let lora = LoraPins {
            spi: p.SPI2,
            sck: p.GPIO12.into(),
            miso: p.GPIO13.into(),
            mosi: p.GPIO11.into(),
            nss: p.GPIO10.into(),
            reset: p.GPIO5.into(),
            busy: p.GPIO4.into(),
            dio1: p.GPIO1.into(),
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
            wake: Some(p.GPIO0.into()),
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

    fn log_boot() {
        pmu::log_boot();
    }
}
