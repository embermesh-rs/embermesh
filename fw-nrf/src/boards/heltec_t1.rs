//! Heltec Mesh Node T1 (nRF52840, SX1262, no external flash).
//!
//! Every value is checked against ZephCore's `boards/nrf52840/heltec_t1` devicetree
//! (`heltec_t1_nrf52840.dts`, `-pinctrl.dtsi`, `board.conf`, `README.md`):
//!
//! | function | pin |
//! |---|---|
//! | LoRa SPIM2 | SCK P1.13, MOSI P1.14, MISO P0.03 |
//! | NSS / NRESET / BUSY / DIO1 | P1.11 / P0.02 / P0.29 / P0.31 (DIO1 pulled down) |
//! | RF switch | none: the uPG2179 is driven by DIO2 |
//! | battery | AIN3 = P0.05, divider enable P0.11 (high during a read), `mV = raw * 17728 / 4096` |
//! | LED (active low) | white P0.16 = `led0` = `lora-tx-led` |
//! | rails (active low, held off = high) | GNSS P0.04, sensors P1.06, TFT P0.13, backlight P0.15 |
//! | GNSS UC6580 (feature `gps`) | UART0 RX P0.08 (TX P0.07 unused), 115200, reset P0.26 active low |
//! | buzzer (PAM8904 DIN, NFC1 pin) | P0.09 held low |
//! | TFT ST7735S (feature `display`) | SPIM3: SCK P1.00, MOSI P0.24 (write only); CS P0.12, D/C P0.22, RES P0.20 |
//! | user button (next page) | P1.10 (held at reset it enters the bootloader's DFU) |
//! | function button (previous page, wakes from System OFF) | P0.14 |

#[cfg(feature = "gps")]
use em_app::gps::GpsCaps;
use em_radio::{LoraChipKind, LoraHwCaps, PaMode, Tcxo};
#[cfg(feature = "display")]
use embassy_nrf::gpio::{Input as GpioInput, Pull};
use embassy_nrf::gpio::{Level, Output, OutputDrive};
use embassy_nrf::saadc::Input;
use embermesh::ext::battery_curve::OCV_GENERIC;
use heapless::Vec;

use crate::board::{
    BatteryHw, BatterySpec, BoardDef, BoardParts, BoardSpec, DisplaySpec, EnableMode, Leds,
    LoraPins, WakePin, park, park_raw,
};
#[cfg(feature = "display")]
use crate::board::{DisplayButtons, DisplayHw};
#[cfg(feature = "gps")]
use crate::chip::gps::GpsHw;
use crate::chip::st7735::Panel;
use crate::chip::{ChipParts, WiredParts, chip_parts};

/// The Heltec Mesh Node T1 board.
#[derive(Debug)]
pub struct HeltecT1;

/// The T1's description.
pub static SPEC: BoardSpec = BoardSpec {
    name: "heltec_t1",
    // CONFIG_ZEPHCORE_BOARD_NAME.
    manufacturer: "Heltec Mesh Node T1",
    lora: LoraHwCaps {
        chip: LoraChipKind::Sx1262,
        // X3 is a TCXO supplied from DIO3: 1.8 V, 5 ms.
        tcxo: Some(Tcxo {
            mv: 1800,
            startup_us: 5000,
        }),
        // dio2-tx-enable; the antenna switch follows DIO2.
        dio2_rf_switch: true,
        // No MCU-driven RF switch lines.
        rx_tx_enable_pins: false,
        // 22 dBm is ZephCore's default (the datasheet rates 21 +/- 1 dBm).
        max_power_dbm: 22,
        regulator_dcdc: true,
        pa_mode: PaMode::Table,
    },
    battery: Some(BatterySpec {
        mult: 17728,
        // ZephCore: regulator_enable, k_msleep(10), read, regulator_disable.
        enable: Some(EnableMode::PerReadHigh { settle_us: 10_000 }),
    }),
    ext_flash: None,
    // lora-tx-led and led0 are the same white LED.
    radio_led: true,
    hb_led: true,
    // No board battery curve: ZephCore's default, `battery_curve_default.ocv_mv[0]`.
    battery_full_mv: OCV_GENERIC[0],
    // Wakes from System OFF on the function button, P0.14 (pull-up, active low), not on sw0
    // (user_button, P1.10) as ZephCore's `zephyr_poweroff.c` does: measured on the T1, the
    // Adafruit bootloader reads P1.10 held at reset as a DFU request, so waking with that button
    // lands in BLE OTA instead of the app.
    wake_button: Some(WakePin {
        port: 0,
        pin: 14,
        active_high: false,
    }),
    // ZephCore's T1 devicetree: ST7735S panel N096-1608TBBIG09-C08, landscape, MADCTL 0x68 (MX |
    // MV | BGR), no inversion, caset 0..159 and raset 24..103 (so offsets 0 and 24). The mono-tft
    // wrapper writes 0xFFFF for a lit pixel; here the colours come from `pure::theme`.
    display: Some(DisplaySpec {
        panel: Panel {
            x_offset: 0,
            y_offset: 24,
            madctl: 0x68,
            invert: false,
        },
        // VScreen_Ctrl P0.13 and LED_K P0.15 drive P-FETs: active low.
        power_active_low: true,
        backlight_active_low: true,
        // regulator startup-delay-us = 10000.
        power_settle_ms: 10,
        backlight_timeout_s: 10,
        quarter_turn: false,
        prev_wakes_only: false,
        buzzer: Some(9),
        single_button: false,
        manual_light: false,
    }),
    // `&reg1 { regulator-initial-mode = <NRF5X_REG_MODE_DCDC>; }` (heltec_t1_nrf52840.dts).
    nrf_dcdc_reg1: true,
    xtal: None,
    // NRESET P0.02 (`reset-gpios`, heltec_t1_nrf52840.dts).
    lora_nreset: (0, 2),
    // ZephCore's power-off disables `sensor_power` (P1.06) and has the UI switch the display
    // off (`tft_pwr_enable` P0.13 and `disp_pwr_enable` P0.15, both active low, so high is off);
    // the buzzer's DIN (P0.09) idles low. All of them are parked at these levels from boot, so a
    // CLI `poweroff`, which does not pass through the display task, leaves the panel dark too.
    // The white LED (P0.16, active low) goes off as well: the LED task cannot run once the executor
    // halts, so a lit LED would stay lit.
    off_pins: &[
        (0, 16, Level::High),
        (1, 6, Level::High),
        (0, 13, Level::High),
        (0, 15, Level::High),
        (0, 9, Level::Low),
    ],
    hibernate_keep: &[],
    // An SX1262 board.
    // ZephCore's default TX power (no `CONFIG_ZEPHCORE_DEFAULT_TX_POWER_DBM` in `board.conf`).
    default_tx_dbm: None,
    lr2021: None,
    lr1110: None,
};

impl BoardDef for HeltecT1 {
    const SPEC: BoardSpec = SPEC;

    fn take(p: embassy_nrf::Peripherals) -> (BoardParts, ChipParts) {
        // The white LED is lit while P0.16 floats (its gate has no pull-up): drive it off at the
        // very start.
        let white = Output::new(p.P0_16, Level::High, OutputDrive::Standard);

        let mut parked = Vec::new();
        // The GNSS rail (VGNSS_Ctrl, P0.04, active low) is off; with the `gps` feature the GPS task
        // owns it and the UC6580's reset (GNSS_RST, P0.26, active low, held asserted while off).
        #[cfg(not(feature = "gps"))]
        park(&mut parked, p.P0_04.into(), Level::High);
        #[cfg(feature = "gps")]
        let gps = Some(GpsHw {
            uarte: p.UARTE0,
            timer: p.TIMER1,
            ppi_a: p.PPI_CH0,
            ppi_b: p.PPI_CH1,
            ppi_group: p.PPI_GROUP0,
            // GNSS_TX -> nRF P0.08 (the schematic's pin table has the two names swapped, see the
            // README of ZephCore's board). The MCU's own TX, P0.07, is left undriven: the module
            // takes no commands, and a high level into an unpowered module would back-feed it.
            rx: p.P0_08.into(),
            rail: Output::new(p.P0_04, Level::High, OutputDrive::Standard),
            rail_active_low: true,
            rail_raw: (0, 4),
            reset: Some(Output::new(p.P0_26, Level::Low, OutputDrive::Standard)),
            reset_active_low: true,
            reset_raw: Some((0, 26)),
            wake_pulse: None,
            // No backup supply or standby pin is wired: every standby is a full power-off.
            caps: GpsCaps {
                standby_keeps_state: false,
            },
            baud: embassy_nrf::uarte::Baudrate::Baud115200,
        });
        park(&mut parked, p.P1_06.into(), Level::High); // sensor rail off
        // With the `display` feature the TFT rail and backlight (both held off here) belong to
        // the display task, which also gets the SPIM3 bus and the panel's control lines.
        #[cfg(feature = "display")]
        let display = Some(DisplayHw {
            spi: p.SPI3,
            sck: p.P1_00.into(),
            mosi: p.P0_24.into(),
            cs: Output::new(p.P0_12, Level::High, OutputDrive::Standard),
            dc: Output::new(p.P0_22, Level::Low, OutputDrive::Standard),
            rst: Output::new(p.P0_20, Level::High, OutputDrive::Standard),
            power: Some(Output::new(p.P0_13, Level::High, OutputDrive::Standard)),
            busy: None,
            backlight: Some(Output::new(p.P0_15, Level::High, OutputDrive::Standard)),
            // sw0 = user_button (P1.10, KEY_0: next page) and page_prev_button (P0.14, KEY_LEFT).
            buttons: Some(DisplayButtons {
                next: GpioInput::new(p.P1_10, Pull::Up),
                prev: Some(GpioInput::new(p.P0_14, Pull::Up)),
            }),
        });
        #[cfg(not(feature = "display"))]
        {
            park(&mut parked, p.P0_13.into(), Level::High); // TFT rail off
            park(&mut parked, p.P0_15.into(), Level::High); // backlight off
        }
        park_raw(0, 9, Level::Low); // buzzer idle; P0.09 is an NFC pin, see `park_raw`
        // ADC divider off until a read.
        let adc_enable = Output::new(p.P0_11, Level::Low, OutputDrive::Standard);

        let lora = LoraPins {
            spi: crate::chip::LoraSpi::Spim2(p.SPI2),
            sck: p.P1_13.into(),
            miso: p.P0_03.into(),
            mosi: p.P1_14.into(),
            nss: p.P1_11.into(),
            reset: p.P0_02.into(),
            busy: p.P0_29.into(),
            dio1: p.P0_31.into(),
            rx_en: None,
            tx_en: None,
            lna_bypass: None,
        };
        let battery = BatteryHw {
            spec: SPEC.battery.expect("the T1 measures its battery"),
            ain: p.P0_05.degrade_saadc(),
            enable: Some(adc_enable),
        };
        let board = BoardParts {
            spec: &SPEC,
            lora,
            leds: Leds {
                heartbeat: Some(white),
                radio: None,
                shared: true,
            },
            battery: Some(battery),
            parked,
            #[cfg(feature = "display")]
            display,
            #[cfg(feature = "gps")]
            gps,
            // No free UART pins: UARTE0 is the GPS.
            #[cfg(all(feature = "rs232-bridge", feature = "nrf52840"))]
            bridge_uart: None,
            // No environment-sensor bus.
            #[cfg(all(feature = "env-sensors", feature = "nrf52840"))]
            env_i2c: None,
        };
        (board, chip_parts!(p, None, WiredParts { usbd: p.USBD }))
    }
}
