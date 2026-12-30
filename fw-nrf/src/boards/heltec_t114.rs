//! Heltec Mesh Node T114 (nRF52840, SX1262, GNSS, ST7789 TFT, MX25R1635F QSPI flash), headless.
//!
//! **Untested on hardware.** Every value is taken from ZephCore's `boards/nrf52840/heltec_t114`
//! (`heltec_t114_nrf52840.dts`, `-pinctrl.dtsi`, `board.conf`, `no_display.conf`), checked
//! against upstream MeshCore's `variants/heltec_t114` (`variant.h`, `T114Board.{h,cpp}`,
//! `platformio.ini`) and Meshtastic's `heltec_mesh_node_t114` `variant.h`. Where they disagree,
//! ZephCore is followed (below), except the battery multiplier, which is MeshCore's.
//!
//! | function | pin |
//! |---|---|
//! | LoRa SPIM2 | SCK P0.19, MOSI P0.22, MISO P0.23 |
//! | NSS / NRESET / BUSY / DIO1 | P0.24 / P0.25 / P0.17 / P0.20 (DIO1 pulled down) |
//! | RF switch | DIO2 drives it (no MCU lines); TCXO on DIO3, 1.8 V, 5 ms |
//! | battery | AIN2 = P0.04, divider enable P0.06 (high during a read), `mV = raw * 17640 / 4096` |
//! | LED (active low) | P1.03 = `led0` = `lora-tx-led` |
//! | user button (the only one; wakes from System OFF) | P1.10, pulled up, low when pressed |
//! | VEXT (GNSS supply, also the I2C QuickLink header) | P0.21, active high |
//! | GNSS (feature `gps`) | UART0 RX P1.05 (TX P1.07 undriven), 9600, reset P1.06 active low |
//! | TFT ST7789 (not driven: headless) | panel supply P0.03 and backlight P0.15, both active low, held high (off) |
//! | WS2812 LEDs | P0.14, not driven |
//! | I2C (`i2c0`) | SDA P0.07, SCL P0.08: not used (below) |
//! | QSPI MX25R1635F | not used (ZephCore disables it) |
//!
//! # Differences between the sources
//!
//! * Battery multiplier: MeshCore reads with the 3.0 V reference and multiplies by 4.9, which is
//!   `3600 * 4.9 = 17640` at this firmware's 3.6 V full scale. ZephCore has 17728 (4.9 plus
//!   0.5 % for the SAADC gain error); Meshtastic has 4.916. MeshCore's is used.
//! * MeshCore drives P1.05 high as `SX126X_POWER_EN`, but P1.05 is the GNSS module's TX line into
//!   the MCU (MeshCore's own `PIN_GPS_TX=37`, ZephCore's and Meshtastic's UART RX). ZephCore does
//!   not drive it as an output, and neither does this firmware.
//! * GNSS UART direction: ZephCore's pinctrl has MCU TX P1.07 and RX P1.05, as MeshCore's
//!   `PIN_GPS_RX=39` / `PIN_GPS_TX=37`. Meshtastic's comments name the lines the other way round,
//!   but its `PIN_SERIAL1_RX` is P1.05 too.
//! * GNSS module: ZephCore says ATGM336H, Meshtastic L76K; both at 9600 baud, plain NMEA.
//!   Meshtastic's standby (P1.02) and PPS (P1.04) lines are not used by ZephCore, nor here.
//! * I2C: ZephCore's `i2c0` (and MeshCore's `ENV_PIN_SDA/SCL`, `Wire1`) is SDA P0.07, SCL P0.08;
//!   Meshtastic has `Wire1` on P0.16/P0.13 and `Wire` on P0.26/P0.27 (an RTC footprint).
//!
//! # Display
//!
//! The images are headless: nothing drives the ST7789. Its supply switch (P0.03) and backlight
//! (P0.15) are both active low, so they are held high from boot, as in ZephCore's
//! `no_display.conf` build, and the panel stays unpowered. Its SPI, chip select, D/C and reset
//! pins are left undriven, so nothing feeds the unpowered panel.
//!
//! # Environment sensors
//!
//! The I2C header's supply is VEXT, which the GPS task switches off between fixes, so a sensor
//! task would lose its sensors with every GPS power-down. No environment sensor is read here.

#[cfg(feature = "gps")]
use em_app::gps::GpsCaps;
use em_radio::{LoraChipKind, LoraHwCaps, PaMode, Tcxo};
use embassy_nrf::gpio::{Level, Output, OutputDrive};
use embassy_nrf::saadc::Input;
use embermesh::ext::battery_curve::OCV_GENERIC;
use heapless::Vec;

use crate::board::{
    BatteryHw, BatterySpec, BoardDef, BoardParts, BoardSpec, EnableMode, Leds, LoraPins, WakePin,
    park,
};
#[cfg(feature = "gps")]
use crate::chip::gps::GpsHw;
use crate::chip::{ChipParts, WiredParts, chip_parts};

/// The Heltec Mesh Node T114.
#[derive(Debug)]
pub struct HeltecT114;

/// The highest SX1262 setting, dBm: the chip's own maximum (no external PA; MeshCore's
/// `LORA_TX_POWER=22`).
pub const MAX_TX_DBM: i8 = 22;

/// MeshCore's battery multiplier (4.9) at the 3.6 V full scale of [`BatterySpec`]:
/// `3600 * 4.9`.
pub const BATTERY_MULT: u32 = 17_640;

/// The T114's description.
pub static SPEC: BoardSpec = BoardSpec {
    name: "heltec_t114",
    // CONFIG_ZEPHCORE_BOARD_NAME (MeshCore's `getManufacturerName` too).
    manufacturer: "Heltec T114",
    lora: LoraHwCaps {
        chip: LoraChipKind::Sx1262,
        // dio3-tcxo-voltage = SX126X_DIO3_TCXO_1V8, tcxo-power-startup-delay-ms = 5.
        tcxo: Some(Tcxo {
            mv: 1800,
            startup_us: 5000,
        }),
        // dio2-tx-enable.
        dio2_rf_switch: true,
        // No rx-enable-gpios.
        rx_tx_enable_pins: false,
        max_power_dbm: MAX_TX_DBM,
        // No `regulator-ldo` property: Zephyr's sx126x driver uses the DC-DC.
        regulator_dcdc: true,
        pa_mode: PaMode::Table,
    },
    // AIN2 = P0.04; ADC_CTRL P0.06 high for each read (ZephCore: regulator on, read, off;
    // MeshCore: high, 10 ms, read, low).
    battery: Some(BatterySpec {
        mult: BATTERY_MULT,
        enable: Some(EnableMode::PerReadHigh { settle_us: 10_000 }),
    }),
    // ZephCore disables the QSPI flash.
    ext_flash: None,
    // led0 and lora-tx-led are the same LED.
    radio_led: true,
    hb_led: true,
    // No board battery curve: ZephCore's default, `battery_curve_default.ocv_mv[0]`.
    battery_full_mv: OCV_GENERIC[0],
    // sw0 = user_button: P1.10, GPIO_PULL_UP | GPIO_ACTIVE_LOW.
    wake_button: Some(WakePin {
        port: 1,
        pin: 10,
        active_high: false,
    }),
    // Headless (see the module doc).
    display: None,
    // `&reg1 { regulator-initial-mode = <NRF5X_REG_MODE_DCDC>; }` (MeshCore `NRF52BoardDCDC`).
    nrf_dcdc_reg1: true,
    xtal: None,
    // reset-gpios = <&gpio0 25 GPIO_ACTIVE_LOW>.
    lora_nreset: (0, 25),
    // System OFF, after `gps::shutdown`: the LED off (active low: the LED task cannot run once
    // the executor halts, so a lit LED would stay lit), the battery divider off (MeshCore's
    // `initiateShutdown`), and the panel supply and backlight off.
    off_pins: &[
        (1, 3, Level::High),
        (0, 6, Level::Low),
        (0, 3, Level::High),
        (0, 15, Level::High),
    ],
    hibernate_keep: &[],
    // ZephCore's default TX power (no `CONFIG_ZEPHCORE_DEFAULT_TX_POWER_DBM` in `board.conf`).
    default_tx_dbm: None,
    // An SX1262 board.
    lr2021: None,
    lr1110: None,
};

// The SX1262's own maximum; anything above is refused by the driver anyway.
const _: () = assert!(SPEC.lora.max_power_dbm == 22);

impl BoardDef for HeltecT114 {
    const SPEC: BoardSpec = SPEC;

    fn take(p: embassy_nrf::Peripherals) -> (BoardParts, ChipParts) {
        // Active low (the default): high is off.
        let led = Output::new(p.P1_03, Level::High, OutputDrive::Standard);

        let mut parked = Vec::new();
        // The TFT's supply switch and backlight off for the whole run (both active low).
        park(&mut parked, p.P0_03.into(), Level::High);
        park(&mut parked, p.P0_15.into(), Level::High);

        // VEXT (the GNSS supply) is off; with the `gps` feature the GPS task owns it and the
        // module's reset (P1.06, active low, held asserted while off).
        #[cfg(not(feature = "gps"))]
        park(&mut parked, p.P0_21.into(), Level::Low);
        #[cfg(feature = "gps")]
        let gps = Some(GpsHw {
            uarte: p.UARTE0,
            timer: p.TIMER1,
            ppi_a: p.PPI_CH0,
            ppi_b: p.PPI_CH1,
            ppi_group: p.PPI_GROUP0,
            // GNSS TX -> nRF P1.05. The MCU's own TX, P1.07, is left undriven: the module takes
            // no commands, and a high level into an unpowered module would back-feed it.
            rx: p.P1_05.into(),
            // VEXT, active high.
            rail: Output::new(p.P0_21, Level::Low, OutputDrive::Standard),
            rail_active_low: false,
            rail_raw: (0, 21),
            // PIN_GPS_RESET_ACTIVE=LOW.
            reset: Some(Output::new(p.P1_06, Level::Low, OutputDrive::Standard)),
            reset_active_low: true,
            reset_raw: Some((1, 6)),
            wake_pulse: None,
            // No standby line is used: every standby is a full power-off.
            caps: GpsCaps {
                standby_keeps_state: false,
            },
            baud: embassy_nrf::uarte::Baudrate::Baud9600,
        });

        // ADC divider off until a read.
        let adc_enable = Output::new(p.P0_06, Level::Low, OutputDrive::Standard);

        let lora = LoraPins {
            spi: crate::chip::LoraSpi::Spim2(p.SPI2),
            sck: p.P0_19.into(),
            miso: p.P0_23.into(),
            mosi: p.P0_22.into(),
            nss: p.P0_24.into(),
            reset: p.P0_25.into(),
            busy: p.P0_17.into(),
            dio1: p.P0_20.into(),
            rx_en: None,
            tx_en: None,
            lna_bypass: None,
        };
        let battery = BatteryHw {
            spec: SPEC.battery.expect("the T114 measures its battery"),
            ain: p.P0_04.degrade_saadc(),
            enable: Some(adc_enable),
        };
        let board = BoardParts {
            spec: &SPEC,
            lora,
            leds: Leds {
                heartbeat: Some(led),
                radio: None,
                shared: true,
            },
            battery: Some(battery),
            parked,
            #[cfg(feature = "display")]
            display: None,
            #[cfg(feature = "gps")]
            gps,
            // UARTE0 is the GPS.
            #[cfg(all(feature = "rs232-bridge", feature = "nrf52840"))]
            bridge_uart: None,
            // The I2C header is powered from VEXT (see the module doc).
            #[cfg(all(feature = "env-sensors", feature = "nrf52840"))]
            env_i2c: None,
        };
        // QSPI stays unclaimed: ZephCore disables it on this board.
        (board, chip_parts!(p, None, WiredParts { usbd: p.USBD }))
    }
}
