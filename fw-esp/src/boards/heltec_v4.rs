//! Heltec WiFi LoRa 32 V4: V4.2 (GC1109 FEM) and V4.3 (KCT8103L FEM) in one image (ESP32-S3R2:
//! 16 MB flash, 2 MB quad PSRAM in the package; SX1262 behind the FEM; native USB-Serial-JTAG).
//! Headless: the display (OLED or TFT), the Vext rail and the GPS header are left alone.
//!
//! Sources: ZephCore `boards/esp32/heltec_wifi_lora32_v4` (V4.2: `heltec_wifi_lora32_v4_procpu.dts`,
//! `board.overlay`, `board.conf`) and `heltec_wifi_lora32_v43` (V4.3, the same file names), and
//! upstream MeshCore `variants/heltec_v4` (`platformio.ini`, `HeltecV4Board.h`). The FEM is
//! [`super::heltec_fem`]'s.
//!
//! | function | GPIO |
//! |---|---|
//! | LoRa SPI2 (8 MHz) | SCK 9, MOSI 10, MISO 11 |
//! | NSS / NRESET / BUSY / DIO1 | 8 / 12 / 13 / 14 (DIO1 pulled down; DIO2 drives the RF switch) |
//! | FEM supply (VFEM_Ctrl) / enable (CSD) | 7 / 2, high while the node runs |
//! | GC1109 CPS (V4.2) | 46: high while transmitting (`tx_en`) |
//! | KCT8103L CTX (V4.3) | 5: high while transmitting or with `radio.fem.rxgain off` (`lna_bypass`) |
//! | LED (white) | 35, active high: the TX LED (MeshCore `P_LORA_TX_LED=35`) |
//! | user button (PRG) | 0, active low (an RTC GPIO: wakes from deep sleep) |
//! | never driven | Vext 36, OLED 17/18/21, TFT 3/4/15/16/33, GPS 34/38/39/40/41/42 |
//! | battery | GPIO1 = ADC1 channel 0, 100k/390k divider; GPIO37 high while reading (`chip::battery`; ADC1 is borrowed from the entropy source per reading) |
//!
//! # FEM and TX power (safety)
//!
//! The FEM adds its gain to the SX1262's setting: MeshCore sets `LORA_TX_POWER=10` ("the final
//! output will be 22 dBm") and `MAX_LORA_TX_POWER=22` (about 28 dBm out). A fresh node starts at
//! [`DEFAULT_TX_DBM`], and [`MAX_TX_DBM`] caps `set tx`, the companion's set-tx-power and the
//! driver. (ZephCore's V4 `board.conf` starts at 12 dBm; this follows MeshCore's 10.)
//!
//! The image halts at boot on a chip with octal PSRAM (`chip::efuse`): that is a V4-R8, whose
//! GPIO35 to GPIO37 are its PSRAM bus.

use em_radio::{LoraChipKind, LoraHwCaps, PaMode, Tcxo};
use embermesh::ext::battery_curve::OCV_GENERIC;
use esp_hal::gpio::{Level, Output, OutputConfig};
use heapless::Vec;

use super::heltec_fem;
use crate::board::{BoardDef, BoardParts, BoardSpec, Leds, LoraPins, set_leds_active_high};
use crate::chip::battery::BatteryHw;
use crate::chip::{ChipParts, chip_parts};
use crate::pure::board_hw::{FEM_CSD_GPIO, FEM_VFEM_GPIO, HeltecVariant};
use crate::pure::partition::{RAK3112_BONDS, RAK3112_LFS, RAK3112_OTA};

/// The Heltec WiFi LoRa 32 V4 (V4.2 and V4.3).
#[derive(Debug)]
pub struct HeltecV4;

/// The board's facts shared with the host tests.
const VARIANT: HeltecVariant = HeltecVariant::V4;

/// The highest SX1262 setting, dBm: MeshCore's `MAX_LORA_TX_POWER`, about 28 dBm out of the FEM.
pub const MAX_TX_DBM: i8 = 22;

/// The SX1262 setting a fresh node starts with, dBm: MeshCore's `LORA_TX_POWER` (about 22 dBm
/// out of the FEM).
pub const DEFAULT_TX_DBM: i8 = 10;

/// The board's description.
pub const SPEC: BoardSpec = BoardSpec {
    name: "heltec_v4",
    board_name: embermesh::ota_image::BOARD_HELTEC_V4,
    // ZephCore `CONFIG_ZEPHCORE_BOARD_NAME` of the V4.2 (the V4.3's is "Heltec V4.3"; one image
    // serves both).
    manufacturer: "Heltec V4",
    lora: LoraHwCaps {
        chip: LoraChipKind::Sx1262,
        // dio3-tcxo-voltage 1.8 V, tcxo-power-startup-delay-ms = 5.
        tcxo: Some(Tcxo {
            mv: 1800,
            startup_us: 5_000,
        }),
        // dio2-tx-enable.
        dio2_rf_switch: true,
        // The FEM's CPS or CTX (`LoraPins::tx_en`, `LoraPins::lna_bypass`).
        rx_tx_enable_pins: true,
        max_power_dbm: MAX_TX_DBM,
        regulator_dcdc: true,
        pa_mode: PaMode::Table,
    },
    radio_led: true,
    hb_led: false,
    leds_active_high: true,
    battery_full_mv: OCV_GENERIC[0],
    wake_button: Some(0),
    flash_size: 0x100_0000,
    // The RAK3112's 16 MB partition table (ZephCore's 16 MB map).
    bonds: RAK3112_BONDS,
    lfs: RAK3112_LFS,
    ota: Some(RAK3112_OTA),
    lora_nreset: 12,
    // The FEM off for deep sleep: its control line first (`BoardParts::off_pin`, as only the
    // probe knows it), then CSD, then its supply.
    off_pins: &[(FEM_CSD_GPIO, Level::Low), (FEM_VFEM_GPIO, Level::Low)],
    default_tx_dbm: Some(DEFAULT_TX_DBM),
    rx_boost_default: true,
    psram: VARIANT.psram(),
    wired: VARIANT.wired(),
    marker: Some(VARIANT.names()),
    efuse_guard: true,
    battery: Some(VARIANT.battery()),
    fan: None,
};

// A cap above MeshCore's would overdrive the FEM, and a default above 10 dBm would start a fresh
// node louder than MeshCore does: fail the build, not the hardware.
const _: () = assert!(SPEC.lora.max_power_dbm == 22);
const _: () = assert!(matches!(SPEC.default_tx_dbm, Some(10)));
const _: () = assert!(SPEC.lora.max_power_dbm == VARIANT.max_tx_dbm());
const _: () = assert!(matches!(VARIANT.default_tx_dbm(), Some(DEFAULT_TX_DBM)));

impl BoardDef for HeltecV4 {
    const SPEC: BoardSpec = SPEC;

    fn take(p: esp_hal::peripherals::Peripherals) -> (BoardParts, ChipParts) {
        set_leds_active_high(SPEC.leds_active_high);
        // The TX LED off (active high).
        let radio = Output::new(p.GPIO35, Level::Low, OutputConfig::default());
        // The FEM: supply, probe on GPIO2, the probed part's control line low, CSD high. Only
        // the probed part's line is driven: GPIO46 on a V4.2, GPIO5 on a V4.3.
        let fem = heltec_fem::bring_up(
            p.GPIO7.into(),
            p.GPIO2.into(),
            Some(p.GPIO5.into()),
            Some(p.GPIO46.into()),
            None,
        );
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
            tx_en: fem.tx_en,
            lna_bypass: fem.lna_bypass,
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
            uart0_pins: None,
            off_pin: fem.off_pin,
            battery: Some(BatteryHw::new(p.GPIO1, Some(p.GPIO37.into()))),
            #[cfg(feature = "pa-fan")]
            fan: None,
            #[cfg(feature = "rs232-bridge")]
            bridge_uart: None,
        };
        (board, chip_parts!(p))
    }

    fn log_boot() {
        heltec_fem::log_probe();
    }
}
