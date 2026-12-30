//! RAK4631 WisBlock core: nRF52840 and SX1262 (the RAK4630 module), on a WisBlock base board.
//!
//! **Tested on hardware (repeater):** an in-place upgrade from ZephCore 1.17.4 kept identity and
//! settings, LoRa TX works at 22 dBm and the RAK1906 environment sensors report. Other roles are
//! not yet exercised. Every value is taken from ZephCore's `boards/nrf52840/rak4631`
//! (`board.overlay`, `board.conf`) and Zephyr's `rak4630.dtsi` (the module the overlay builds on):
//!
//! | function | pin |
//! |---|---|
//! | LoRa SPIM2 (Zephyr `spi1`) | SCK P1.11, MOSI P1.12, MISO P1.13 |
//! | NSS / NRESET / BUSY / DIO1 | P1.10 / P1.06 / P1.14 / P1.15 (pulled down) |
//! | RF switch | DIO2 drives it (`dio2-tx-enable`, no MCU lines) |
//! | SX1262 power enable | P1.05, held high (ZephCore's `sx1262_power_en` hog) |
//! | 3V3_S rail (sensor, GPS and display slots) | WB_IO2 P1.02, held high (`v3v3s_en` hog) |
//! | TCXO | DIO3 at 3.3 V, 5 ms start-up |
//! | battery | AIN3 = P0.05, no switch, `mV = raw * 6161 / 4096` |
//! | LEDs (active high) | green P1.03 = `led0`, blue P1.04 = `lora-tx-led` |
//! | user button | P0.09 (NFC1), pulled up, low when pressed; only when NFCPINS already allows (below) |
//! | WisBlock I2C (`i2c0`) | SDA P0.13, SCL P0.14: RAK1901 SHTC3 at 0x70, RAK1906 BME680 at 0x76 (feature `env-sensors`) |
//! | QSPI | disabled, as ZephCore's overlay (the RAK19003 base board has no flash) |
//!
//! The LEDs are the other way round from the RAK3401's: here the green one is the heartbeat and
//! the blue one shows radio activity.
//!
//! # TCXO voltage
//!
//! Zephyr's devicetree gives `dio3-tcxo-voltage = <SX126X_DIO3_TCXO_3V3>` and ZephCore keeps it;
//! upstream MeshCore's `variants/rak4631` drives the TCXO at 1.6 V. If the radio does not come up
//! on hardware, the TCXO voltage is the first thing to check.
//!
//! # RX boost
//!
//! ZephCore's overlay sets `rx-boosted`. Here boosted RX gain is the node preference `rxgain`
//! (default on, as on every SX126x board), not a board value.
//!
//! # NFC pins and the button
//!
//! The user button is on P0.09, an NFC pin, which is a plain GPIO only when `UICR.NFCPINS` is 0.
//! Unlike the RAK3401 (whose radio is on the NFC pins), nothing here needs those pins, so the
//! firmware never writes the UICR on this board: not in the node images, and not in `maint` or
//! `wipe`, which call the same `take`. The button is used only if the pins are already GPIOs
//! (`board::usable_wake_button` reads `NFCPINS` at power-off): then it wakes the node from System
//! OFF. Otherwise the node runs without a button, and after `poweroff` only a reset or a power
//! cycle wakes it. The boot log line `UICR NFCPINS=...` shows which case a board is in (bit 0
//! clear: GPIOs). `SPEC.wake_button` stays the board's wiring.

use em_radio::{LoraChipKind, LoraHwCaps, PaMode, Tcxo};
use embassy_nrf::gpio::{Level, Output, OutputDrive};
use embassy_nrf::saadc::Input;
use embermesh::ext::battery_curve::OCV_GENERIC;
use heapless::Vec;

use crate::board::{
    BatteryHw, BatterySpec, BoardDef, BoardParts, BoardSpec, Leds, LoraPins, WakePin, park,
    set_leds_active_high,
};
use crate::chip::{ChipParts, WiredParts, chip_parts};

/// The RAK4631 WisBlock core.
#[derive(Debug)]
pub struct Rak4631;

/// The highest SX1262 setting, dBm: the chip's own maximum (no external PA).
pub const MAX_TX_DBM: i8 = 22;

/// The board's description.
pub static SPEC: BoardSpec = BoardSpec {
    name: "rak4631",
    // CONFIG_ZEPHCORE_BOARD_NAME.
    manufacturer: "RAK 4631",
    lora: LoraHwCaps {
        chip: LoraChipKind::Sx1262,
        // dio3-tcxo-voltage = SX126X_DIO3_TCXO_3V3, tcxo-power-startup-delay-ms = 5.
        tcxo: Some(Tcxo {
            mv: 3300,
            startup_us: 5000,
        }),
        // dio2-tx-enable.
        dio2_rf_switch: true,
        // ZephCore deletes `rx-enable-gpios` (P1.05 is the module's power enable, not a switch).
        rx_tx_enable_pins: false,
        max_power_dbm: MAX_TX_DBM,
        // No `regulator-ldo` property: Zephyr's sx126x driver uses the DC-DC.
        regulator_dcdc: true,
        pa_mode: PaMode::Table,
    },
    // AIN3 = P0.05, vbat-mv-multiplier = 6161; no enable switch.
    battery: Some(BatterySpec {
        mult: 6161,
        enable: None,
    }),
    // ZephCore's overlay disables the QSPI flash.
    ext_flash: None,
    // lora-tx-led = blue, led0 = green.
    radio_led: true,
    hb_led: true,
    // No board battery curve: ZephCore's default, `battery_curve_default.ocv_mv[0]`.
    battery_full_mv: OCV_GENERIC[0],
    // `user_button`: P0.09, GPIO_PULL_UP | GPIO_ACTIVE_LOW (`sw0`, the wake-up source). Used only
    // while `UICR.NFCPINS` has the pin as a GPIO (`board::usable_wake_button`).
    wake_button: Some(WakePin {
        port: 0,
        pin: 9,
        active_high: false,
    }),
    display: None,
    // `&reg1 { regulator-initial-mode = <NRF5X_REG_MODE_DCDC>; }` (rak4630.dtsi).
    nrf_dcdc_reg1: true,
    xtal: None,
    // reset-gpios = <&gpio1 6 GPIO_ACTIVE_LOW>.
    lora_nreset: (1, 6),
    // ZephCore's `poweroff-gpios`: the SX1262 power enable (P1.05) and 3V3_S (P1.02) go low last,
    // or the GPIO latch keeps them on through System OFF. The LEDs (green P1.03, blue P1.04) go
    // off too (active high: the LED task cannot run once the executor halts, so a lit LED would
    // stay lit).
    off_pins: &[
        (1, 5, Level::Low),
        (1, 2, Level::Low),
        (1, 3, Level::Low),
        (1, 4, Level::Low),
    ],
    hibernate_keep: &[],
    // An SX1262 board.
    // ZephCore's default TX power (no `CONFIG_ZEPHCORE_DEFAULT_TX_POWER_DBM` in `board.conf`).
    default_tx_dbm: None,
    lr2021: None,
    lr1110: None,
};

// The SX1262's own maximum; anything above is refused by the driver anyway.
const _: () = assert!(SPEC.lora.max_power_dbm == 22);

impl BoardDef for Rak4631 {
    const SPEC: BoardSpec = SPEC;

    fn take(p: embassy_nrf::Peripherals) -> (BoardParts, ChipParts) {
        // No `uicr::ensure_nfc_pins_gpio()`: the UICR is left as it is (see the module doc).
        set_leds_active_high();
        let heartbeat = Output::new(p.P1_03, Level::Low, OutputDrive::Standard); // green, off
        let radio = Output::new(p.P1_04, Level::Low, OutputDrive::Standard); // blue, off

        // 3V3_S first (the sensor slots and the I2C pull-ups of the base board), then the SX1262
        // power enable; 10 ms for the rails to settle before the radio reset.
        let mut parked = Vec::new();
        park(&mut parked, p.P1_02.into(), Level::High);
        park(&mut parked, p.P1_05.into(), Level::High);
        // 10 ms at 64 MHz.
        cortex_m::asm::delay(640_000);

        let lora = LoraPins {
            spi: crate::chip::LoraSpi::Spim2(p.SPI2),
            sck: p.P1_11.into(),
            miso: p.P1_13.into(),
            mosi: p.P1_12.into(),
            nss: p.P1_10.into(),
            reset: p.P1_06.into(),
            busy: p.P1_14.into(),
            dio1: p.P1_15.into(),
            rx_en: None,
            tx_en: None,
            lna_bypass: None,
        };
        let battery = BatteryHw {
            spec: SPEC.battery.expect("the RAK4631 measures its battery"),
            ain: p.P0_05.degrade_saadc(),
            enable: None,
        };
        let board = BoardParts {
            spec: &SPEC,
            lora,
            leds: Leds {
                heartbeat: Some(heartbeat),
                radio: Some(radio),
                shared: false,
            },
            battery: Some(battery),
            parked,
            #[cfg(feature = "display")]
            display: None,
            // ZephCore's RAK1910 GPS on `uart1` (P0.15/P0.16) is not driven here.
            #[cfg(feature = "gps")]
            gps: None,
            #[cfg(all(feature = "rs232-bridge", feature = "nrf52840"))]
            bridge_uart: None,
            // WisBlock `i2c0`: SDA P0.13, SCL P0.14.
            #[cfg(all(feature = "env-sensors", feature = "nrf52840"))]
            env_i2c: Some(crate::chip::env_i2c::EnvI2cHw {
                twim: p.TWISPI0,
                sda: p.P0_13.into(),
                scl: p.P0_14.into(),
            }),
        };
        // QSPI stays unclaimed: ZephCore disables it on this board.
        (board, chip_parts!(p, None, WiredParts { usbd: p.USBD }))
    }
}
