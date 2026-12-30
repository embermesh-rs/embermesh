//! Seeed SenseCAP Card Tracker T1000-E (nRF52840, LR1110, Airoha AG3335 GNSS, no screen).
//!
//! **Tested on hardware (companion):** it sends and receives on a mesh, the LR1110 (firmware
//! 0x0307) probes and configures, the battery reading works and the GPS sends NMEA data. A GPS
//! position fix, the repeater role and a soak are not confirmed. Every value is taken from upstream MeshCore's
//! `variants/t1000-e` (`variant.h`, `variant.cpp`, `target.cpp`, `T1000eBoard.h`,
//! `AirohaGpsDriver.h`) and ZephCore's `boards/nrf52840/t1000_e` (`t1000_e_nrf52840.dts`,
//! `-pinctrl.dtsi`, `board.overlay`, `board.conf`); the two agree on every pin:
//!
//! | function | pin |
//! |---|---|
//! | LoRa SPIM2 (Zephyr `spi1`) | SCK P0.11, MOSI P1.09, MISO P1.08 |
//! | NSS / NRESET / BUSY / DIO9 (IRQ, pulled down) | P0.12 / P1.10 / P0.07 / P1.01 |
//! | RF switch | LR1110 DIO5..DIO8 (`SetDioAsRfSwitch`), no MCU lines |
//! | LR1110 power | none (always on) |
//! | battery | AIN0 = P0.02, `mV = raw * 7236 / 4096`; sensor rail 3V3_EN P1.06 high during a read |
//! | green LED (active high) | P0.24 |
//! | user button (active high, external pull-down; wakes from System OFF) | P0.06 |
//! | GNSS AG3335 UART0 (feature `gps`) | RX P0.14 (TX P0.13 undriven), 115200 |
//! | GNSS enable GPS_EN / reset GPS_RESET / RTC_INT / VRTC_EN | P1.11 / P1.15 / P0.15 / P0.08 |
//! | GNSS GPS_RESETB (active-low reset) / SLEEP_INT | P1.14 (input, pull-up) / P1.12 (low) |
//! | buzzer enable / buzzer | P1.05 / P0.25 (both held low) |
//! | accelerometer power (QMA6100P) | P1.07 (held low) |
//!
//! # Differences between the sources
//!
//! * The bootloader's `board.h` has the button active low and the LED on at low; MeshCore and
//!   ZephCore have both active high. This file follows MeshCore and ZephCore.
//! * ZephCore's pinctrl header calls the GNSS an "L76K at 9600 baud"; its devicetree
//!   (`current-speed = <115200>`) and MeshCore (`GPS_BAUDRATE 115200`) say AG3335 at 115200.
//! * MeshCore's `getManufacturerName` is "Seeed Tracker T1000-E"; ZephCore's board name is
//!   "T1000-E", which is used.
//! * MeshCore leaves the LR1110 regulator at RadioLib's default (LDO); ZephCore's driver selects
//!   the DC-DC (`regulator_dcdc`).
//!
//! # Power
//!
//! Every enable is low at reset. `take` parks the buzzer and accelerometer rails, GPS_SLEEP_INT
//! and the buzzer pin low, GPS_VRTC_EN high (the receiver's backup domain stays powered, as
//! MeshCore's `variant.cpp` and ZephCore do) and leaves GPS_RESETB as an input with the pull-up
//! (the AG3335 stays in reset if it floats low). Without feature `gps` (the tool images) the
//! GNSS enable, reset and RTC_INT are parked low too; with it the GPS task owns them.
//!
//! # NFC pins and the UICR
//!
//! The firmware never writes the UICR. Nothing here uses the NFC pins (P0.09, P0.10); ZephCore's
//! `nfct-pins-as-gpios` is not reproduced.

#[cfg(feature = "gps")]
use em_app::gps::GpsCaps;
use em_radio::lr1110::{Lr1110Config, RfSwitchConfig};
use em_radio::{LoraChipKind, LoraHwCaps, PaMode, Tcxo};
use embassy_nrf::gpio::{Input, Level, Output, OutputDrive, Pull};
use embassy_nrf::saadc::Input as SaadcInput;
use embermesh::ext::battery_curve::OCV_GENERIC;
use heapless::Vec;

use crate::board::{
    BatteryHw, BatterySpec, BoardDef, BoardParts, BoardSpec, EnableMode, Leds, LoraPins, WakePin,
    park, set_leds_active_high,
};
#[cfg(feature = "gps")]
use crate::chip::gps::GpsHw;
use crate::chip::{ChipParts, WiredParts, chip_parts};

/// The Seeed T1000-E board.
#[derive(Debug)]
pub struct SeeedT1000e;

/// The highest LR1110 setting, dBm: the high-power PA's maximum.
pub const MAX_TX_DBM: i8 = 22;

/// The T1000-E's description.
pub static SPEC: BoardSpec = BoardSpec {
    name: "seeed_t1000e",
    // CONFIG_ZEPHCORE_BOARD_NAME.
    manufacturer: "T1000-E",
    lora: LoraHwCaps {
        chip: LoraChipKind::Lr1110,
        // tcxo-voltage = <1600>, tcxo-power-startup-delay-ms = <5>.
        tcxo: Some(Tcxo {
            mv: 1600,
            startup_us: 5000,
        }),
        // The RF switch is on the LR1110's DIO5..DIO8 (`Lr1110Config::rf_switch`).
        dio2_rf_switch: false,
        rx_tx_enable_pins: false,
        max_power_dbm: MAX_TX_DBM,
        // ZephCore's `lr11xx_hw_init` selects the DC-DC regulator.
        regulator_dcdc: true,
        pa_mode: PaMode::Table,
    },
    // AIN0 = P0.02, vbat-mv-multiplier = 7236 (2:1 divider, +0.5 % SAADC gain correction);
    // 3V3_EN (P1.06) high for each read (ZephCore: regulator on, 10 ms, read, off).
    battery: Some(BatterySpec {
        mult: 7236,
        enable: Some(EnableMode::PerReadHigh { settle_us: 10_000 }),
    }),
    ext_flash: None,
    // One green LED.
    radio_led: false,
    hb_led: true,
    // No board battery curve: ZephCore's default, `battery_curve_default.ocv_mv[0]`.
    battery_full_mv: OCV_GENERIC[0],
    // `user_button`: P0.06, GPIO_ACTIVE_HIGH, external pull-down (`sw0`, the wake-up source).
    // Here `wait_released` is a no-op: without a button task the P0.06 input buffer is not
    // connected, so the pin always reads low and the wait ends at once. No button triggers
    // power-off on this board; the pin only wakes the chip from System OFF.
    wake_button: Some(WakePin {
        port: 0,
        pin: 6,
        active_high: true,
    }),
    display: None,
    // The nRF52840's REG1 runs in DC-DC mode (MeshCore `NRF52BoardDCDC`).
    nrf_dcdc_reg1: true,
    xtal: None,
    // reset-gpios = <&gpio1 10 GPIO_ACTIVE_LOW>.
    lora_nreset: (1, 10),
    // System OFF, after `gps::shutdown`: every enable low, as MeshCore's `powerOff` (GNSS
    // VRTC, reset, sleep-int, RTC_INT, enable; buzzer enable; 3V3_EN; accelerometer power),
    // plus GPS_RESETB (P1.14), the buzzer pin and the green LED (P0.24, active-high: the LED task
    // cannot run once the executor halts, so a lit heartbeat would stay lit). The GPIO latch keeps
    // a level through System OFF.
    off_pins: &[
        (1, 15, Level::Low),
        (1, 11, Level::Low),
        (0, 8, Level::Low),
        (1, 14, Level::Low),
        (0, 15, Level::Low),
        (1, 12, Level::Low),
        (1, 6, Level::Low),
        (1, 7, Level::Low),
        (1, 5, Level::Low),
        (0, 25, Level::Low),
        (0, 24, Level::Low),
    ],
    hibernate_keep: &[],
    default_tx_dbm: None,
    lr2021: None,
    // target.cpp's RF switch table, DIO5 = bit 0 .. DIO8 = bit 3: standby 0000, RX H L L H,
    // TX H H L H, TX_HP L H L H, TX_HF 0, GNSS L L H L, WIFI 0. RX boosted (`rx-boosted`);
    // PA: high power, VBAT supply, duty cycle 4, hpSel 7 (ZephCore `lr11xx_lora.c`).
    lr1110: Some(Lr1110Config {
        rf_switch: RfSwitchConfig {
            enable: 0x0F,
            standby: 0x00,
            rx: 0x09,
            tx: 0x0B,
            tx_hp: 0x0A,
            tx_hf: 0x00,
            gnss: 0x04,
            wifi: 0x00,
        },
        rx_boosted: true,
        pa_duty_cycle: 4,
        pa_hp_sel: 7,
    }),
};

// The high-power PA's maximum; the driver refuses anything above.
const _: () = assert!(SPEC.lora.max_power_dbm == 22);

impl BoardDef for SeeedT1000e {
    const SPEC: BoardSpec = SPEC;

    fn take(p: embassy_nrf::Peripherals) -> (BoardParts, ChipParts) {
        // No UICR write (see the module doc).
        set_leds_active_high();
        let green = Output::new(p.P0_24, Level::Low, OutputDrive::Standard); // off

        // Everything that can draw current stays off: buzzer enable and pin, accelerometer
        // power, GPS_SLEEP_INT. The GNSS backup supply (VRTC) stays on.
        let mut parked = Vec::new();
        park(&mut parked, p.P1_05.into(), Level::Low);
        park(&mut parked, p.P0_25.into(), Level::Low);
        park(&mut parked, p.P1_07.into(), Level::Low);
        park(&mut parked, p.P1_12.into(), Level::Low);
        park(&mut parked, p.P0_08.into(), Level::High);
        // GPS_RESETB is the module's active-low reset: an input with the pull-up, never driven.
        // Leaked, so the pin keeps its configuration (the input buffer and the pull-up).
        core::mem::forget(Input::new(p.P1_14, Pull::Up));

        // The GNSS enable, reset and RTC_INT belong to the GPS task when it is built.
        #[cfg(not(feature = "gps"))]
        {
            park(&mut parked, p.P1_11.into(), Level::Low);
            park(&mut parked, p.P1_15.into(), Level::Low);
            park(&mut parked, p.P0_15.into(), Level::Low);
        }
        #[cfg(feature = "gps")]
        let gps = Some(GpsHw {
            uarte: p.UARTE0,
            timer: p.TIMER1,
            ppi_a: p.PPI_CH0,
            ppi_b: p.PPI_CH1,
            ppi_group: p.PPI_GROUP0,
            // GNSS TX -> nRF P0.14. The MCU's own TX, P0.13, is left undriven: receive only, no
            // $PAIR commands.
            rx: p.P0_14.into(),
            // GPS_EN, active high.
            rail: Output::new(p.P1_11, Level::Low, OutputDrive::Standard),
            rail_active_low: false,
            rail_raw: (1, 11),
            // GPS_RESET, an active-high pulse; held asserted while the module is off.
            reset: Some(Output::new(p.P1_15, Level::High, OutputDrive::Standard)),
            reset_active_low: false,
            reset_raw: Some((1, 15)),
            // GPS_RTC_INT: low, pulsed high for 5 ms after the reset is released.
            wake_pulse: Some(Output::new(p.P0_15, Level::Low, OutputDrive::Standard)),
            // No standby: every standby is a power-off (VRTC alone keeps the backup domain).
            caps: GpsCaps {
                standby_keeps_state: false,
            },
            baud: embassy_nrf::uarte::Baudrate::Baud115200,
        });

        // The sensor rail (3V3_EN) feeds the battery divider: low between reads.
        let adc_enable = Output::new(p.P1_06, Level::Low, OutputDrive::Standard);

        let lora = LoraPins {
            spi: crate::chip::LoraSpi::Spim2(p.SPI2),
            sck: p.P0_11.into(),
            miso: p.P1_08.into(),
            mosi: p.P1_09.into(),
            nss: p.P0_12.into(),
            reset: p.P1_10.into(),
            busy: p.P0_07.into(),
            // DIO9, the LR1110's interrupt line (pulled down by the driver setup).
            dio1: p.P1_01.into(),
            rx_en: None,
            tx_en: None,
            lna_bypass: None,
        };
        let battery = BatteryHw {
            spec: SPEC.battery.expect("the T1000-E measures its battery"),
            ain: p.P0_02.degrade_saadc(),
            enable: Some(adc_enable),
        };
        let board = BoardParts {
            spec: &SPEC,
            lora,
            leds: Leds {
                heartbeat: Some(green),
                radio: None,
                shared: false,
            },
            battery: Some(battery),
            parked,
            #[cfg(feature = "display")]
            display: None,
            #[cfg(feature = "gps")]
            gps,
            // UARTE0 is the GPS; no header.
            #[cfg(all(feature = "rs232-bridge", feature = "nrf52840"))]
            bridge_uart: None,
            // No environment sensors: the I2C bus has only the accelerometer.
            #[cfg(all(feature = "env-sensors", feature = "nrf52840"))]
            env_i2c: None,
        };
        // QSPI stays unclaimed: no external flash.
        (board, chip_parts!(p, None, WiredParts { usbd: p.USBD }))
    }
}
