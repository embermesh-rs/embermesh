//! Seeed XIAO ESP32-S3 with the Wio-SX1262 (8 MB flash).
//!
//! Values from ZephCore's `boards/esp32/xiao_esp32s3` overlay and upstream MeshCore's
//! `variants/xiao_s3_wio`:
//!
//! | function | GPIO |
//! |---|---|
//! | LoRa SPI2 (8 MHz) | SCK 7, MISO 8, MOSI 9 |
//! | NSS / NRESET / BUSY / DIO1 | 41 / 42 / 40 / 39 (DIO1 pulled down) |
//! | RF switch RXEN | 38, active high (TX side: DIO2) |
//! | user button | 21, active low, pulled up (an RTC GPIO: wakes from deep sleep) |
//! | LED | none: the user LED shares GPIO21 with the button, so ZephCore deletes `led0` |
//! | RS-232 bridge (UART1) | TX 43 (D6), RX 44 (D7); feature `rs232-bridge` |
//!
//! The SX1262 runs a 1.8 V TCXO on DIO3 (10 ms start-up) and its DC-DC regulator.

use em_radio::{LoraChipKind, LoraHwCaps, PaMode, Tcxo};
use embermesh::ext::battery_curve::OCV_GENERIC;
use heapless::Vec;

use crate::board::{
    BoardDef, BoardParts, BoardSpec, Leds, LoraPins, PsramKind, WiredKind, set_leds_active_high,
};
use crate::chip::{ChipParts, chip_parts};
use crate::pure::partition::{XIAO_ESP32S3_BONDS, XIAO_ESP32S3_LFS, XIAO_ESP32S3_OTA};

/// The XIAO ESP32-S3 with the Wio-SX1262.
#[derive(Debug)]
pub struct XiaoEsp32s3;

/// The board's description.
pub const SPEC: BoardSpec = BoardSpec {
    name: "xiao_esp32s3",
    board_name: embermesh::ota_image::BOARD_XIAO_ESP32S3,
    // ZephCore `board.conf`: CONFIG_ZEPHCORE_BOARD_NAME.
    manufacturer: "XIAO ESP32-S3",
    lora: LoraHwCaps {
        chip: LoraChipKind::Sx1262,
        // dio3-tcxo-voltage 1.8 V, tcxo-power-startup-delay-ms = 10.
        tcxo: Some(Tcxo {
            mv: 1800,
            startup_us: 10_000,
        }),
        dio2_rf_switch: true,
        // RXEN only; the TX side is DIO2.
        rx_tx_enable_pins: true,
        max_power_dbm: 22,
        regulator_dcdc: true,
        pa_mode: PaMode::Table,
    },
    radio_led: false,
    hb_led: false,
    leds_active_high: false,
    // No board battery curve: ZephCore's default.
    battery_full_mv: OCV_GENERIC[0],
    wake_button: Some(21),
    flash_size: 0x80_0000,
    bonds: XIAO_ESP32S3_BONDS,
    lfs: XIAO_ESP32S3_LFS,
    ota: Some(XIAO_ESP32S3_OTA),
    lora_nreset: 42,
    // No switched rail: power-off only holds the LoRa NRESET low.
    off_pins: &[],
    default_tx_dbm: None,
    rx_boost_default: true,
    // 8 MB octal PSRAM (ESP32-S3R8).
    psram: PsramKind::Octal8M,
    wired: WiredKind::UsbJtag,
    marker: None,
    efuse_guard: false,
    battery: None,
    fan: None,
};

impl BoardDef for XiaoEsp32s3 {
    const SPEC: BoardSpec = SPEC;

    fn take(p: esp_hal::peripherals::Peripherals) -> (BoardParts, ChipParts) {
        set_leds_active_high(SPEC.leds_active_high);
        let lora = LoraPins {
            spi: p.SPI2,
            sck: p.GPIO7.into(),
            miso: p.GPIO8.into(),
            mosi: p.GPIO9.into(),
            nss: p.GPIO41.into(),
            reset: p.GPIO42.into(),
            busy: p.GPIO40.into(),
            dio1: p.GPIO39.into(),
            rx_en: Some(p.GPIO38.into()),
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
            wake: Some(p.GPIO21.into()),
            parked: Vec::new(),
            uart0_pins: None,
            off_pin: None,
            battery: None,
            #[cfg(feature = "pa-fan")]
            fan: None,
            // The RS-232 bridge: UART1 on D6 = GPIO43 (TX), D7 = GPIO44 (RX).
            #[cfg(feature = "rs232-bridge")]
            bridge_uart: Some(crate::bridge::uart::BridgeUartHw {
                uart: p.UART1,
                tx: p.GPIO43.into(),
                rx: p.GPIO44.into(),
            }),
        };
        (board, chip_parts!(p))
    }
}
