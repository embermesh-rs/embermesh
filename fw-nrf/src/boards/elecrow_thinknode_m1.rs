//! Elecrow ThinkNode M1 (nRF52840, SX1262 with a TCXO, SSD1681 e-paper, GPS, buzzer, 2 MB QSPI
//! flash).
//!
//! **Untested on hardware.** Every value is taken from ZephCore's `thinknode_m1` board (devicetree,
//! `-pinctrl.dtsi`, `board.conf`), checked against upstream MeshCore's `variants/thinknode_m1`,
//! Meshtastic's `ELECROW-ThinkNode-M1` variant and the OTAFIX bootloader's `boards/thinknode_m1`.
//! It is wired much like the LilyGo T-Echo.
//!
//! | function | pin |
//! |---|---|
//! | LoRa SPIM2 | SCK P0.19, MOSI P0.22, MISO P0.23 |
//! | NSS / NRESET / BUSY / DIO1 | P0.24 / P0.25 / P0.17 / P0.20 (DIO1 pulled down) |
//! | RF switch | none: DIO2 drives it; TCXO on DIO3, 1.8 V, 5 ms |
//! | rails (active high, on at boot) | board power P0.12, TCXO enable P0.21 |
//! | battery | AIN2 = P0.04, `mV = raw * 7236 / 4096`, no switch |
//! | LEDs (active high) | red P1.04 (heartbeat), blue P0.13 (radio); P1.06 also drives the red one, not used |
//! | e-paper SSD1681 200x200 (feature `display`) | SPIM3: SCK P0.31, MOSI P0.29; CS P0.30, D/C P0.28, RES P0.02, BUSY P0.03 |
//! | front light | P1.11, active high |
//! | GPS (feature `gps`) | UART0 RX P1.09 (TX P1.08 **not driven**), 9600, standby P1.02 (high = run) |
//! | GPS reset | P1.05, held high (released on V1.0) |
//! | GPS switch (V1.0) or 0.8 V core enable (V2.0) | P1.01: **never driven or read** |
//! | QSPI MX25R1635F, 2 MB | SCK P1.14, CSN P1.15, IO0 P1.12, IO1 P1.13, IO2 P0.07, IO3 P0.05 |
//! | page button (next page) | P1.10 (held at reset it enters the bootloader's DFU) |
//! | function button (front light; wakes from System OFF) | P1.07 |
//! | buzzer (passive, driven with a tone) | P0.06, low from boot |
//!
//! Not driven: USB detect P1.03 and the PCF8563 clock (I2C P0.26/P0.27).
//!
//! # Hardware versions and the GPS
//!
//! V1.0 has an L76K-class receiver at 9600 baud, which is what this board drives. V2.0 has an
//! AG3352 at 115200 baud whose reset is the other way round, so P1.05 high holds it in reset: the
//! node works, without a GPS. P1.01 is the switch's output on V1.0 and the receiver's 0.8 V core
//! enable on V2.0. Driving it could fight the switch, so nothing here configures it.
//!
//! # Differences between the sources
//!
//! * **P1.05.** ZephCore has it as the GPS reset (active low), MeshCore as the LoRa power enable
//!   (as on the T-Echo). Both hold it high, and so does this board.
//! * **TCXO voltage.** ZephCore and MeshCore use 1.8 V, Meshtastic 3.3 V. 1.8 V is used. If the
//!   SX1262 reports a clock error on real hardware, try 3.3 V.
//! * **Battery multiplier.** ZephCore's 7236 is used; MeshCore's is 7200 here.
//! * **GPS off.** ZephCore notes that the V1.0 receiver may ignore its standby line, and that only
//!   holding it in reset (P1.05 low) stops its draw. P1.05 stays high here, so the receiver may
//!   keep drawing current while the GPS is off. To be measured.
//! * **DC-DC.** ZephCore's devicetree runs the nRF's REG1 as a DC-DC converter, which is used;
//!   MeshCore's board class leaves the LDO on.
//! * **Buttons.** ZephCore's second button is "enter". Here it is the light key, as the T-Echo's
//!   touch pad.
//! * **LEDs.** Only P1.04 drives the red LED here; P1.06, its second line, is left alone.
//! * The manufacturer string is ZephCore's board name, `ThinkNode M1`; MeshCore's is
//!   `Elecrow ThinkNode-M1`.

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
    BatteryHw, BatterySpec, BoardDef, BoardParts, BoardSpec, DisplaySpec, ExtFlashSpec, Leds,
    LoraPins, WakePin, park, set_leds_active_high,
};
#[cfg(feature = "display")]
use crate::board::{DisplayButtons, DisplayHw};
#[cfg(feature = "gps")]
use crate::chip::gps::GpsHw;
use crate::chip::st7735::Panel;
use crate::chip::{ChipParts, QspiParts, WiredParts, chip_parts};

/// The Elecrow ThinkNode M1 board.
#[derive(Debug)]
pub struct ElecrowThinknodeM1;

/// The ThinkNode M1's description.
pub static SPEC: BoardSpec = BoardSpec {
    name: "elecrow_thinknode_m1",
    // CONFIG_ZEPHCORE_BOARD_NAME.
    manufacturer: "ThinkNode M1",
    lora: LoraHwCaps {
        chip: LoraChipKind::Sx1262,
        // dio3-tcxo-voltage = SX126X_DIO3_TCXO_1V8, tcxo-power-startup-delay-ms = 5.
        tcxo: Some(Tcxo {
            mv: 1800,
            startup_us: 5_000,
        }),
        // dio2-tx-enable.
        dio2_rf_switch: true,
        rx_tx_enable_pins: false,
        max_power_dbm: 22,
        // No `regulator-ldo` property: Zephyr's sx126x driver uses the DC-DC.
        regulator_dcdc: true,
        pa_mode: PaMode::Table,
    },
    // AIN2 = P0.04, vbat-mv-multiplier = 7236; no enable switch.
    battery: Some(BatterySpec {
        mult: 7236,
        enable: None,
    }),
    // MX25R1635F: jedec-id c2 28 15, 2 MB, one partition over all of it (`qspi_storage`), has-dpd;
    // the release wait is the design's 50 us (`qspi-ext.dtsi`).
    ext_flash: Some(ExtFlashSpec {
        // The devicetree's MX25R1635F. With another part `/ext` is absent; the log shows its id.
        jedec_id: &[[0xC2, 0x28, 0x15]],
        size: 0x20_0000,
        part_offset: 0,
        part_len: 0x20_0000,
        dpd_exit_us: 50,
    }),
    // lora-tx-led = blue, led0 = red.
    radio_led: true,
    hb_led: true,
    // No board battery curve: ZephCore's default, `battery_curve_default.ocv_mv[0]`.
    battery_full_mv: OCV_GENERIC[0],
    // The function button, P1.07 (pull-up, active low), not the page button (P1.10): the
    // bootloader reads P1.10 held at reset as a DFU request, as on the T-Echo.
    wake_button: Some(WakePin {
        port: 1,
        pin: 7,
        active_high: false,
    }),
    // SSD1681 1.54", 200x200, mounted in the controller's own orientation (`rotation = <270>`
    // where the T-Echo has 180; rotation 0 in MeshCore and Meshtastic where it has 3). The ST7735 `panel` is unused by the e-paper
    // driver (no window offsets or MADCTL). The front light goes off after the display
    // auto-off time (ZephCore's UI default).
    display: Some(DisplaySpec {
        panel: Panel {
            x_offset: 0,
            y_offset: 0,
            madctl: 0,
            invert: false,
        },
        power_active_low: false,
        backlight_active_low: false,
        power_settle_ms: 0,
        backlight_timeout_s: 10,
        quarter_turn: false,
        // The function button is the light key, as the T-Echo's touch pad.
        prev_wakes_only: true,
        // P0.06, a passive buzzer.
        buzzer: Some(6),
        // Two buttons: page and function.
        single_button: false,
        // Messages redraw the e-paper without lighting it; the function button lights it.
        manual_light: true,
    }),
    // `&reg1 { regulator-initial-mode = <NRF5X_REG_MODE_DCDC>; }` (ZephCore).
    nrf_dcdc_reg1: true,
    xtal: None,
    // NRESET P0.25.
    lora_nreset: (0, 25),
    // As on the T-Echo: the boot-on rails (P0.12, P0.21) and P1.05 stay as they are, the LoRa
    // NRESET is held low, and the e-paper keeps its picture. The front light, the buzzer line (a
    // tone may have been cut short high) and the LEDs (their task has stopped) go off. The GPS
    // standby line (P1.02) goes with `gps::shutdown`.
    off_pins: &[
        (1, 11, Level::Low),
        (0, 6, Level::Low),
        (1, 4, Level::Low),
        (0, 13, Level::Low),
    ],
    hibernate_keep: &[],
    // An SX1262 board.
    // ZephCore's default TX power (no `CONFIG_ZEPHCORE_DEFAULT_TX_POWER_DBM` in `board.conf`).
    default_tx_dbm: None,
    lr2021: None,
    lr1110: None,
};

impl BoardDef for ElecrowThinknodeM1 {
    const SPEC: BoardSpec = SPEC;

    fn take(p: embassy_nrf::Peripherals) -> (BoardParts, ChipParts) {
        // LEDs off first (active high).
        set_leds_active_high();
        let heartbeat = Output::new(p.P1_04, Level::Low, OutputDrive::Standard); // red
        let radio = Output::new(p.P0_13, Level::Low, OutputDrive::Standard); // blue
        let mut parked = Vec::new();
        // The buzzer's line low; the buzzer task (feature `display`) toggles it.
        park(&mut parked, p.P0_06.into(), Level::Low);

        // Board power, the GPS reset (released on V1.0), TCXO.
        park(&mut parked, p.P0_12.into(), Level::High);
        park(&mut parked, p.P1_05.into(), Level::High);
        park(&mut parked, p.P0_21.into(), Level::High);
        // 10 ms at 64 MHz: the rails' settle floor (`startup-delay-us = 10000`); the radio
        // reset adds more.
        cortex_m::asm::delay(640_000);

        // The GPS standby line (P1.02): with the `gps` feature the GPS task owns it.
        #[cfg(feature = "gps")]
        let gps = Some(GpsHw {
            uarte: p.UARTE0,
            timer: p.TIMER1,
            ppi_a: p.PPI_CH0,
            ppi_b: p.PPI_CH1,
            ppi_group: p.PPI_GROUP0,
            // GPS TX -> nRF P1.09. The MCU's TX (P1.08) is left undriven: no command is sent.
            rx: p.P1_09.into(),
            rail: Output::new(p.P1_02, Level::Low, OutputDrive::Standard),
            rail_active_low: false,
            rail_raw: (1, 2),
            // The reset (P1.05) is released above and never asserted.
            reset: None,
            reset_active_low: false,
            reset_raw: None,
            wake_pulse: None,
            // No standby command is sent: every standby counts as a full power-off.
            caps: GpsCaps {
                standby_keeps_state: false,
            },
            baud: embassy_nrf::uarte::Baudrate::Baud9600,
        });
        #[cfg(not(feature = "gps"))]
        park(&mut parked, p.P1_02.into(), Level::Low);

        // E-paper: with `display` the display task owns the bus, the control lines and the
        // front light; without it the controller's select is parked high and the light off.
        #[cfg(feature = "display")]
        let display = Some(DisplayHw {
            spi: p.SPI3,
            sck: p.P0_31.into(),
            mosi: p.P0_29.into(),
            cs: Output::new(p.P0_30, Level::High, OutputDrive::Standard),
            dc: Output::new(p.P0_28, Level::Low, OutputDrive::Standard),
            rst: Output::new(p.P0_02, Level::High, OutputDrive::Standard),
            // The panel has no supply switch of its own (the board power rail feeds it).
            power: None,
            busy: Some(GpioInput::new(p.P0_03, Pull::None)),
            backlight: Some(Output::new(p.P1_11, Level::Low, OutputDrive::Standard)),
            // The page button (next page, taps and holds) and the function button.
            buttons: Some(DisplayButtons {
                next: GpioInput::new(p.P1_10, Pull::Up),
                prev: Some(GpioInput::new(p.P1_07, Pull::Up)),
            }),
        });
        #[cfg(not(feature = "display"))]
        {
            park(&mut parked, p.P0_30.into(), Level::High);
            park(&mut parked, p.P1_11.into(), Level::Low);
        }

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
            spec: SPEC.battery.expect("the ThinkNode M1 measures its battery"),
            ain: p.P0_04.degrade_saadc(),
            enable: None,
        };
        let qspi = QspiParts {
            qspi: p.QSPI,
            sck: p.P1_14.into(),
            csn: p.P1_15.into(),
            io0: p.P1_12.into(),
            io1: p.P1_13.into(),
            io2: p.P0_07.into(),
            io3: p.P0_05.into(),
            jedec: SPEC
                .ext_flash
                .expect("the ThinkNode M1 has an external flash")
                .jedec_id,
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
            // No free UART pins: UARTE0 is the GPS.
            #[cfg(all(feature = "rs232-bridge", feature = "nrf52840"))]
            bridge_uart: None,
            // No environment-sensor bus.
            #[cfg(all(feature = "env-sensors", feature = "nrf52840"))]
            env_i2c: None,
        };
        (
            board,
            chip_parts!(p, Some(qspi), WiredParts { usbd: p.USBD }),
        )
    }
}
