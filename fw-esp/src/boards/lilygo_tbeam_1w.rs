//! LilyGo T-Beam 1W (ESP32-S3-WROOM-1 N16R8: 16 MB quad flash, 8 MB octal PSRAM; an SX1262
//! module behind a 1 W PA; native USB-Serial-JTAG). Headless: the OLED and the GPS are left alone.
//!
//! **Tested on hardware (companion).** The other roles, running from a battery and the fan under a
//! long, hot transmission are not confirmed.
//!
//! Values from LilyGo's T-Beam 1W pin map and upstream MeshCore's T-Beam 1W variant:
//!
//! | function | GPIO |
//! |---|---|
//! | LoRa SPI2 (8 MHz) | SCK 13, MISO 12, MOSI 11 |
//! | NSS / NRESET / BUSY / DIO1 | 15 / 3 / 38 / 1 (DIO2 drives the TX switch) |
//! | radio supply (`LDO_EN`) | 40: high while the node runs, [`RADIO_POWER_SETTLE_MS`] before the radio is touched; low in deep sleep |
//! | LNA control (`CTL`, RXEN) | 21: high while receiving, low while transmitting and asleep |
//! | SD card chip select | 10, parked high (the card shares the radio's bus) |
//! | PA fan | 41, high = on ([`crate::fan`]) |
//! | PA thermistor | 14 = ADC2 channel 3 (borrowed from the entropy source per reading) |
//! | LED | 18, active high: the TX LED |
//! | BOOT button | 0, active low (an RTC GPIO: wakes from deep sleep) |
//! | battery | 4 = ADC1 channel 3, ×3 divider, a 2S pack (6.0 V to 8.4 V) |
//! | RS-232 bridge (UART1) | TX 43, RX 44 (the chip's UART0 pins); feature `rs232-bridge` |
//! | never driven | GPS 5/6/7/16, OLED I2C 8/9, the user button 17, the octal PSRAM 33 to 37 |
//!
//! # TX power (safety)
//!
//! MeshCore's `MAX_LORA_TX_POWER=22` (about 32 dBm out of the PA) is the cap; a fresh node starts
//! at 10 dBm (about 20 dBm out), as the Heltec V4 does. Test at low power first.
//!
//! The image halts at boot on a chip without octal PSRAM (`chip::efuse`), as the V4-R8's does.

use em_radio::{LoraChipKind, LoraHwCaps, PaMode, Tcxo};
use esp_hal::delay::Delay;
use esp_hal::gpio::{AnyPin, Level, Output, OutputConfig};
use heapless::Vec;

use crate::board::{
    BoardDef, BoardParts, BoardSpec, Leds, LoraPins, PsramKind, WiredKind, park,
    set_leds_active_high,
};
use crate::chip::battery::BatteryHw;
use crate::chip::{ChipParts, chip_parts};
use crate::fan::FanHw;
use crate::pure::board_hw::TBEAM_1W_NAMES;
use crate::pure::board_hw::tbeam_1w::{
    BATTERY, BATTERY_FULL_MV, DEFAULT_TX_DBM, FAN_GPIO, LED_GPIO, LORA_NRESET_GPIO, MAX_TX_DBM,
    RADIO_POWER_GPIO, RADIO_POWER_SETTLE_MS, RXEN_GPIO,
};
use crate::pure::fan::TBEAM_1W_NTC;
use crate::pure::partition::{RAK3112_BONDS, RAK3112_LFS, RAK3112_OTA};

/// The LilyGo T-Beam 1W.
#[derive(Debug)]
pub struct LilygoTbeam1w;

/// The board's description.
pub const SPEC: BoardSpec = BoardSpec {
    name: "lilygo_tbeam_1w",
    board_name: embermesh::ota_image::BOARD_LILYGO_TBEAM_1W,
    manufacturer: "LilyGo T-Beam 1W",
    lora: LoraHwCaps {
        chip: LoraChipKind::Sx1262,
        // MeshCore's `SX126X_DIO3_TCXO_VOLTAGE=3.0`. The module's TCXO has no public datasheet;
        // Meshtastic uses 1.8 V. Checked on the bench.
        tcxo: Some(Tcxo {
            mv: 3000,
            startup_us: 5_000,
        }),
        dio2_rf_switch: true,
        // RXEN (`LoraPins::rx_en`).
        rx_tx_enable_pins: true,
        max_power_dbm: MAX_TX_DBM,
        regulator_dcdc: true,
        // The PA behind the SX1262 needs an evenly stepped drive level, not the bare-chip table.
        pa_mode: PaMode::External,
    },
    radio_led: true,
    hb_led: false,
    leds_active_high: true,
    battery_full_mv: BATTERY_FULL_MV,
    wake_button: Some(0),
    flash_size: 0x100_0000,
    // The RAK3112's 16 MB partition table.
    bonds: RAK3112_BONDS,
    lfs: RAK3112_LFS,
    ota: Some(RAK3112_OTA),
    lora_nreset: LORA_NRESET_GPIO,
    // Deep sleep: the LNA off, the fan off, the LED off, then the radio's supply off.
    off_pins: &[
        (RXEN_GPIO, Level::Low),
        (FAN_GPIO, Level::Low),
        (LED_GPIO, Level::Low),
        (RADIO_POWER_GPIO, Level::Low),
    ],
    default_tx_dbm: Some(DEFAULT_TX_DBM),
    rx_boost_default: true,
    // 8 MB octal PSRAM in the module.
    psram: PsramKind::Octal8M,
    wired: WiredKind::UsbJtag,
    marker: Some(&TBEAM_1W_NAMES),
    efuse_guard: true,
    battery: Some(BATTERY),
    fan: Some(TBEAM_1W_NTC),
};

// The PA's cap and start: fail the build, not the PA.
const _: () = assert!(SPEC.lora.max_power_dbm == 22);
const _: () = assert!(matches!(SPEC.default_tx_dbm, Some(10)));

impl BoardDef for LilygoTbeam1w {
    const SPEC: BoardSpec = SPEC;

    fn take(p: esp_hal::peripherals::Peripherals) -> (BoardParts, ChipParts) {
        set_leds_active_high(SPEC.leds_active_high);
        // The TX LED off (active high).
        let radio = Output::new(p.GPIO18, Level::Low, OutputConfig::default());
        // The SD card deselected for the whole run (held high in deep sleep too).
        let mut parked = Vec::new();
        park(&mut parked, p.GPIO10.into(), Level::High);
        // RXEN (the LNA control) driven low before the radio's supply comes up, so the pad never
        // floats. The radio driver later takes the pin over and raises it while receiving.
        let rxen: AnyPin<'static> = p.GPIO21.into();
        // SAFETY: the copy only drives the pad low here, and is gone (esp-hal's `Output` has no
        // `Drop`: the pad stays driven) before the radio driver gets `rxen` in `LoraPins`; no
        // other user of GPIO21 runs in between.
        #[allow(unsafe_code)]
        let _rxen_low = Output::new(
            unsafe { rxen.clone_unchecked() },
            Level::Low,
            OutputConfig::default(),
        );
        // The radio's supply on. Not parked: a parked pin is held at its run level in deep sleep,
        // and this one goes low there (`off_pins`). esp-hal's `Output` has no `Drop`, so the pin
        // stays driven after the driver goes.
        let _radio_power = Output::new(p.GPIO40, Level::High, OutputConfig::default());
        Delay::new().delay_millis(RADIO_POWER_SETTLE_MS);
        // The fan on until the first reading (fail-safe); the fan task takes it over.
        let fan_out = Output::new(p.GPIO41, Level::High, OutputConfig::default());
        let lora = LoraPins {
            spi: p.SPI2,
            sck: p.GPIO13.into(),
            miso: p.GPIO12.into(),
            mosi: p.GPIO11.into(),
            nss: p.GPIO15.into(),
            reset: p.GPIO3.into(),
            busy: p.GPIO38.into(),
            dio1: p.GPIO1.into(),
            // The radio driver creates it low and raises it while receiving.
            rx_en: Some(rxen),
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
            parked,
            uart0_pins: None,
            off_pin: None,
            battery: Some(BatteryHw::new_gpio4(p.GPIO4)),
            fan: Some(FanHw::new(fan_out, p.GPIO14)),
            // The RS-232 bridge: UART1 on GPIO43 (TX), GPIO44 (RX).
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
