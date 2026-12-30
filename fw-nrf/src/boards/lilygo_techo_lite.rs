//! LilyGo T-Echo Lite (nRF52840, SX1262 module with a TCXO, 1.22" SSD1681 e-paper, an optional
//! L76K GPS module, one button).
//!
//! **Untested on hardware.** ZephCore has no such board. Every value is taken from LilyGo's own
//! repository (the README, `t_echo_lite_config.h` and `Original_Test`), checked against upstream MeshCore's
//! `variants/lilygo_techo_lite` and Meshtastic's `t-echo-lite` variant.
//!
//! | function | pin |
//! |---|---|
//! | 3.3 V supply of the radio, the screen and the flash (RT9080) | P0.30, high |
//! | LoRa SPIM2 | SCK P0.13, MOSI P0.15, MISO P0.17 |
//! | NSS / NRESET / BUSY / DIO1 | P0.11 / P0.07 / P0.14 / P1.08 (DIO1 pulled down) |
//! | RF switch | TX P0.27, RX P1.01: one high at a time, both low when idle; DIO2 (P0.05) is not on it |
//! | TCXO | DIO3, 3.0 V, 10 ms |
//! | battery | AIN0 = P0.02, `mV = raw * 7200 / 4096`, switched by P0.31 (high during a read) |
//! | LEDs (active low) | green P1.07 (radio), blue P1.05 (heartbeat), red P1.14 (off) |
//! | e-paper GDEM0122T61, SSD1681, 192x176 (feature `display`) | SPIM3: SCK P0.19, MOSI P0.20; CS P0.22, D/C P0.21, RES P0.28, BUSY P0.03 |
//! | e-paper supply (or bus select, below) | P1.12, low |
//! | GPS module, optional (feature `gps`) | UART0 RX P1.10 (TX P0.29 **not driven**), 9600, supply P1.11 (high = on), wake P1.13 (high = run) |
//! | button (wakes from System OFF) | P0.24 |
//! | reset button | P0.18: **left alone** |
//! | QSPI flash, 4 MB, not used | CS P0.12, held high; SCK P0.04, IO P0.06, P0.08, P1.09, P0.26 not driven |
//!
//! There is no front light and no buzzer. Not driven either: the GPS pulse P1.15 and I2C
//! (P1.04/P1.02). The version without a screen ("Core") has the same pins and bootloader; it runs
//! these images, with nothing to see.
//!
//! # Differences between the sources
//!
//! * **TCXO voltage.** LilyGo and MeshCore use 3.0 V, Meshtastic 1.8 V. 3.0 V is used.
//! * **P1.12.** LilyGo names it `SCREEN_BS1` (the controller's bus select, low = 4-wire SPI),
//!   MeshCore and Meshtastic the panel's power switch (low = on). It is held low for the whole
//!   run, which is right for both.
//! * **Partial refresh.** LilyGo's README says that the panel has no fast refresh and advises full
//!   refreshes only. The panel's datasheet lists a partial refresh (0.3 s, full 2 s), and
//!   MeshCore and Meshtastic use it, and so does this board, with a full one after a number of
//!   partial ones. If a real panel keeps ghosts, look here first.
//! * **Gate lines.** The datasheet sets 176 gate lines (0xAF), as here; GxEPD2's driver, which
//!   LilyGo and MeshCore use, sends 200 (0xC7).
//! * **GPS pins.** MeshCore's comments mix up the two directions; its serial port, LilyGo and
//!   Meshtastic agree that the module's TX is on P1.10.
//! * The manufacturer string is MeshCore's, `LilyGo T-Echo Lite`.
//!
//! # Power off
//!
//! The nRF52840 does not run from the P0.30 supply, so it is cut before System OFF, as MeshCore's
//! `shutdownPeripherals` does. A pin left high into a part without supply feeds it through its
//! input protection, so the pins into that supply go low first (`off_pins`).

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

/// The LilyGo T-Echo Lite board.
#[derive(Debug)]
pub struct LilygoTechoLite;

/// The T-Echo Lite's description.
pub static SPEC: BoardSpec = BoardSpec {
    name: "lilygo_techo_lite",
    // MeshCore's name: ZephCore does not have the board.
    manufacturer: "LilyGo T-Echo Lite",
    lora: LoraHwCaps {
        chip: LoraChipKind::Sx1262,
        // LilyGo's `setTCXO(3.0)`; no reference states the start-up time. ZephCore's 5 ms for
        // the T-Echo is not taken over: this is another module, at another voltage.
        tcxo: Some(Tcxo {
            mv: 3000,
            startup_us: 10_000,
        }),
        // Two GPIOs switch it.
        dio2_rf_switch: false,
        rx_tx_enable_pins: true,
        max_power_dbm: 22,
        // The DC-DC, as LilyGo's and MeshCore's.
        regulator_dcdc: true,
        pa_mode: PaMode::Table,
    },
    // AIN0 = P0.02, a 2:1 divider, no curve or multiplier of ZephCore's: MeshCore's
    // `raw * 3000 / 4096 * 2` with its 3.0 V reference is 7200 with ours (3.6 V full scale), and
    // its 10 ms settling time.
    battery: Some(BatterySpec {
        mult: 7200,
        enable: Some(EnableMode::PerReadHigh { settle_us: 10_000 }),
    }),
    // The board's QSPI flash is not used: the data stays in the chip's own flash.
    ext_flash: None,
    // lora-tx-led = green, led0 = blue.
    radio_led: true,
    hb_led: true,
    // No board battery curve: ZephCore's default, `battery_curve_default.ocv_mv[0]`.
    battery_full_mv: OCV_GENERIC[0],
    // The one button, as MeshCore's shutdown arms it.
    wake_button: Some(WakePin {
        port: 0,
        pin: 24,
        active_high: false,
    }),
    // SSD1681 1.22", 192x176 (feature `epd-192x176`), mounted in the controller's own
    // orientation. The ST7735 `panel` is unused by the e-paper driver.
    display: Some(DisplaySpec {
        panel: Panel {
            x_offset: 0,
            y_offset: 0,
            madctl: 0,
            invert: false,
        },
        power_active_low: true,
        backlight_active_low: false,
        power_settle_ms: 0,
        // No light: how long the controller stays awake after a press, for quick page turns.
        backlight_timeout_s: 10,
        quarter_turn: false,
        prev_wakes_only: false,
        buzzer: None,
        // One button: two taps are the previous page.
        single_button: true,
        // Messages redraw the e-paper; there is nothing to light.
        manual_light: true,
    }),
    // MeshCore's `NRF52BoardDCDC`.
    nrf_dcdc_reg1: true,
    xtal: None,
    // NRESET P0.07.
    lora_nreset: (0, 7),
    // System OFF, in this order (NRESET is low and `gps::shutdown` has run before). First every
    // pin driven into the P0.30 supply's parts goes low: the LoRa NSS, the RF switch, the
    // e-paper's select, reset and data/command, the flash's select. With NRESET low the NSS
    // edge cannot wake the radio, and the e-paper is in deep sleep and keeps its picture. Then the
    // battery divider off and the LEDs dark (active low), and last the supply itself. P1.12 is
    // already low.
    off_pins: &[
        (0, 11, Level::Low),
        (1, 1, Level::Low),
        (0, 27, Level::Low),
        (0, 22, Level::Low),
        (0, 28, Level::Low),
        (0, 21, Level::Low),
        (0, 12, Level::Low),
        (0, 31, Level::Low),
        (1, 7, Level::High),
        (1, 5, Level::High),
        (1, 14, Level::High),
        (0, 30, Level::Low),
    ],
    hibernate_keep: &[],
    // An SX1262 board.
    // The SX1262's 22 dBm, as MeshCore's `LORA_TX_POWER`.
    default_tx_dbm: None,
    lr2021: None,
    lr1110: None,
};

impl BoardDef for LilygoTechoLite {
    const SPEC: BoardSpec = SPEC;
    const EPD_SIZE: (usize, usize) = (192, 176);

    fn take(p: embassy_nrf::Peripherals) -> (BoardParts, ChipParts) {
        let mut parked = Vec::new();
        // The 3.3 V supply of the radio, the screen and the flash before anything drives them.
        park(&mut parked, p.P0_30.into(), Level::High);
        // 10 ms at 64 MHz for it to settle, as MeshCore.
        cortex_m::asm::delay(640_000);

        // LEDs off (active low).
        let heartbeat = Output::new(p.P1_05, Level::High, OutputDrive::Standard); // blue
        let radio = Output::new(p.P1_07, Level::High, OutputDrive::Standard); // green
        park(&mut parked, p.P1_14.into(), Level::High); // red off

        // The RF switch idle, in every image: TX here, RX by its registers, because the radio
        // makes its own output of it later (created low too).
        let tx_en = Output::new(p.P0_27, Level::Low, OutputDrive::Standard);
        park_raw(1, 1, Level::Low);

        // The unused flash deselected; the panel supplied (or on 4-wire SPI) for the whole run.
        park(&mut parked, p.P0_12.into(), Level::High);
        park(&mut parked, p.P1_12.into(), Level::Low);

        // The GPS module's supply and wake line: with the `gps` feature the GPS task owns them.
        #[cfg(feature = "gps")]
        let gps = Some(GpsHw {
            uarte: p.UARTE0,
            timer: p.TIMER1,
            ppi_a: p.PPI_CH0,
            ppi_b: p.PPI_CH1,
            ppi_group: p.PPI_GROUP0,
            // GPS TX -> nRF P1.10. The MCU's TX (P0.29) is left undriven: no command is sent.
            rx: p.P1_10.into(),
            rail: Output::new(p.P1_11, Level::Low, OutputDrive::Standard),
            rail_active_low: false,
            rail_raw: (1, 11),
            // The wake line, high while the module runs and low while it is off: an active low
            // reset does exactly that.
            reset: Some(Output::new(p.P1_13, Level::Low, OutputDrive::Standard)),
            reset_active_low: true,
            reset_raw: Some((1, 13)),
            wake_pulse: None,
            // Every standby is a full power-off.
            caps: GpsCaps {
                standby_keeps_state: false,
            },
            baud: embassy_nrf::uarte::Baudrate::Baud9600,
        });
        #[cfg(not(feature = "gps"))]
        {
            park(&mut parked, p.P1_11.into(), Level::Low);
            park(&mut parked, p.P1_13.into(), Level::Low);
        }

        // E-paper: with `display` the display task owns the bus and the control lines; without
        // it the controller's select is parked high.
        #[cfg(feature = "display")]
        let display = Some(DisplayHw {
            spi: p.SPI3,
            sck: p.P0_19.into(),
            mosi: p.P0_20.into(),
            cs: Output::new(p.P0_22, Level::High, OutputDrive::Standard),
            dc: Output::new(p.P0_21, Level::Low, OutputDrive::Standard),
            rst: Output::new(p.P0_28, Level::High, OutputDrive::Standard),
            // P1.12 stays low for the whole run (above).
            power: None,
            busy: Some(GpioInput::new(p.P0_03, Pull::None)),
            // No front light.
            backlight: None,
            buttons: Some(DisplayButtons {
                next: GpioInput::new(p.P0_24, Pull::Up),
                prev: None,
            }),
        });
        #[cfg(not(feature = "display"))]
        park(&mut parked, p.P0_22.into(), Level::High);

        let lora = LoraPins {
            spi: crate::chip::LoraSpi::Spim2(p.SPI2),
            sck: p.P0_13.into(),
            miso: p.P0_17.into(),
            mosi: p.P0_15.into(),
            nss: p.P0_11.into(),
            reset: p.P0_07.into(),
            busy: p.P0_14.into(),
            dio1: p.P1_08.into(),
            rx_en: Some(p.P1_01.into()),
            tx_en: Some(tx_en),
            lna_bypass: None,
        };
        let battery = BatteryHw {
            spec: SPEC.battery.expect("the T-Echo Lite measures its battery"),
            ain: p.P0_02.degrade_saadc(),
            // The divider off until a read.
            enable: Some(Output::new(p.P0_31, Level::Low, OutputDrive::Standard)),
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
            display,
            #[cfg(feature = "gps")]
            gps,
            // UARTE0 is the GPS.
            #[cfg(all(feature = "rs232-bridge", feature = "nrf52840"))]
            bridge_uart: None,
            // No environment-sensor bus.
            #[cfg(all(feature = "env-sensors", feature = "nrf52840"))]
            env_i2c: None,
        };
        // QSPI stays unclaimed.
        (board, chip_parts!(p, None, WiredParts { usbd: p.USBD }))
    }
}
