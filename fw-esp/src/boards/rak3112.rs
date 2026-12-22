//! RAKwireless RAK3112 (ESP32-S3 + SX1262, 16 MB flash) on a WisBlock base.
//!
//! Values from upstream MeshCore's `variants/rak3112` and the RAK3112 datasheet:
//!
//! | function | GPIO |
//! |---|---|
//! | LoRa SPI2 (8 MHz) | SCK 5, MISO 3, MOSI 6 |
//! | NSS / NRESET / BUSY / DIO1 | 7 / 8 / 48 / 47 (no RXEN: DIO2 drives the RF switch) |
//! | TX LED | 46, active high |
//! | VEXT_EN | 14, parked low (the WisBlock sensor rail stays off) |
//! | battery | GPIO1 / ADC1: not measured (ADC1 is held by the entropy source) |
//! | RS-232 bridge (UART1) | TX 43, RX 44 (the chip's UART0 pins, the WisBlock UART); feature `rs232-bridge` |
//!
//! No user button, so no deep-sleep wake source: a power-off sleeps until reset.

use em_radio::{LoraChipKind, LoraHwCaps, PaMode, Tcxo};
use embermesh::ext::battery_curve::OCV_GENERIC;
use esp_hal::gpio::{Level, Output, OutputConfig};
use heapless::Vec;

use crate::board::{
    BoardDef, BoardParts, BoardSpec, Leds, LoraPins, PsramKind, WiredKind, park,
    set_leds_active_high,
};
use crate::chip::{ChipParts, chip_parts};
use crate::pure::partition::{RAK3112_BONDS, RAK3112_LFS, RAK3112_OTA};

/// The RAK3112.
#[derive(Debug)]
pub struct Rak3112;

/// The board's description.
pub const SPEC: BoardSpec = BoardSpec {
    name: "rak3112",
    board_name: embermesh::ota_image::BOARD_RAK3112,
    // Upstream MeshCore `RAK3112Board::getManufacturerName`.
    manufacturer: "RAK 3112",
    lora: LoraHwCaps {
        chip: LoraChipKind::Sx1262,
        tcxo: Some(Tcxo {
            mv: 1800,
            startup_us: 5000,
        }),
        dio2_rf_switch: true,
        rx_tx_enable_pins: false,
        max_power_dbm: 22,
        regulator_dcdc: true,
        pa_mode: PaMode::Table,
    },
    radio_led: true,
    hb_led: false,
    leds_active_high: true,
    battery_full_mv: OCV_GENERIC[0],
    wake_button: None,
    flash_size: 0x100_0000,
    bonds: RAK3112_BONDS,
    lfs: RAK3112_LFS,
    ota: Some(RAK3112_OTA),
    lora_nreset: 8,
    // VEXT_EN is parked low for the whole run already.
    off_pins: &[],
    default_tx_dbm: None,
    rx_boost_default: true,
    // 8 MB octal PSRAM on the module.
    psram: PsramKind::Octal8M,
    wired: WiredKind::UsbJtag,
    marker: None,
    efuse_guard: false,
    battery: None,
    fan: None,
};

impl BoardDef for Rak3112 {
    const SPEC: BoardSpec = SPEC;

    fn take(p: esp_hal::peripherals::Peripherals) -> (BoardParts, ChipParts) {
        set_leds_active_high(SPEC.leds_active_high);
        // Park first: TX LED off (active high), the sensor rail off.
        let radio = Output::new(p.GPIO46, Level::Low, OutputConfig::default());
        let mut parked = Vec::new();
        park(&mut parked, p.GPIO14.into(), Level::Low);
        let lora = LoraPins {
            spi: p.SPI2,
            sck: p.GPIO5.into(),
            miso: p.GPIO3.into(),
            mosi: p.GPIO6.into(),
            nss: p.GPIO7.into(),
            reset: p.GPIO8.into(),
            busy: p.GPIO48.into(),
            dio1: p.GPIO47.into(),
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
            wake: None,
            parked,
            uart0_pins: None,
            off_pin: None,
            battery: None,
            #[cfg(feature = "pa-fan")]
            fan: None,
            // The RS-232 bridge: UART1 on the WisBlock UART: GPIO43 (TX), GPIO44 (RX).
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
