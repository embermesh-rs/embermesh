//! Elecrow ThinkNode M3 (nRF52840, LR1110, NMEA GNSS, 760 mAh battery, one button, RGB LED,
//! buzzer, no screen, magnetic USB cable).
//!
//! **Untested on hardware.** Every value is taken from ZephCore's `boards/nrf52840/thinknode_m3`
//! (`thinknode_m3.dts`, `-pinctrl.dtsi`, `board.overlay`, `board.conf`), checked against
//! upstream MeshCore's `variants/thinknode_m3` (`variant.h`, `variant.cpp`, `target.cpp`,
//! `ThinkNodeM3Board.{h,cpp}`, `platformio.ini`), Meshtastic's `ELECROW-ThinkNode-M3` variant and
//! the OTAFIX bootloader's `boards/thinknode_m3`.
//!
//! | function | pin |
//! |---|---|
//! | LoRa SPIM2 | SCK P1.13, MOSI P1.14, MISO P1.15 |
//! | NSS / NRESET / BUSY / DIO9 (IRQ, pulled down) | P1.12 / P1.10 / P1.11 / P1.08 |
//! | RF switch | LR1110 DIO5 and DIO6 (`SetDioAsRfSwitch`), no MCU lines |
//! | TCXO | LR1110 supply at 3.3 V, 5 ms start-up |
//! | battery | AIN3 = P0.05, always connected, `mV = raw * 7236 / 4096` |
//! | green / red / blue LED (active low) | P1.03 (heartbeat) / P1.01 / P1.05 (both held off) |
//! | LED power | P0.29, high |
//! | user button (pulled up, low when pressed; wakes from System OFF) | P0.12 |
//! | GNSS UART0 (feature `gps`) | RX P0.20 (TX P0.22 held high, the idle level), 9600, NMEA |
//! | GNSS supply / standby | P0.14 high / P0.21 (high = run, low = standby) |
//! | GNSS reset ("REINIT") | P0.25: **not configured** (below) |
//! | power enables | P0.16 (KEY / PWR_EN), P0.17 (battery), P0.07 (EEPROM), all high |
//! | buzzer / its enables | P0.23 / P1.04 (EN1), P1.02 (EN2), all held low |
//! | accelerometer / temperature-humidity power | P0.02 / P0.03, held low |
//! | I2C (PCF8563 RTC, temperature-humidity sensor) | SDA P0.26, SCL P0.27: not used |
//! | USB present / charging / charge done | P0.31 / P1.00 / P0.24: inputs, not used |
//!
//! # P0.25
//!
//! P0.25 is the GNSS module's "REINIT" line and must float: driving it stops the module from
//! producing NMEA (MeshCore commit 3af5ffe1; ZephCore leaves it undeclared for the same reason).
//! Nothing here claims or configures it, at boot or before System OFF.
//!
//! # Differences between the sources
//!
//! * **TCXO voltage.** MeshCore, Meshtastic and ZephCore's own comments say 3.3 V; ZephCore's
//!   devicetree value is `tcxo-voltage = <1800>`. 3.3 V is used. If the LR1110 reports a clock
//!   error on real hardware, try 1.8 V first.
//! * **Battery multiplier.** ZephCore's 7236 is used. MeshCore's 2.0 with a 2.4 V reference is
//!   7200 here; Meshtastic's 1.75 is lower.
//! * **GNSS power, standby and reset.** ZephCore and MeshCore keep P0.14 high and use P0.21 as the
//!   standby line, as here; Meshtastic calls P0.14 the GPS enable. MeshCore and Meshtastic name
//!   P0.25 as the reset; only MeshCore's current build and ZephCore leave it alone.
//! * **LEDs.** MeshCore blinks the blue LED (P1.05) on transmit. ZephCore has no `lora-tx-led`,
//!   so there is no radio LED and the green LED is the heartbeat. The OTAFIX bootloader's
//!   `board.h` uses the blue one, and has it on at high; the three firmwares have the LEDs on at
//!   low, which is followed.
//! * **P1.02.** Meshtastic names it the buzzer's second enable (EN2) and raises it; MeshCore's
//!   `variant.cpp` raises it too, unnamed; ZephCore does not declare it. It is held low here.
//! * The manufacturer string is ZephCore's board name, `ThinkNode M3`; MeshCore's is
//!   `Elecrow ThinkNode M3`.
//!
//! # Power
//!
//! The buzzer, the sensor supplies and the GNSS standby line are low while the board runs. There is
//! no header or sensor support for the I2C parts, so their supplies stay off. Before System OFF
//! the LEDs and LED supply, the GNSS lines, the buzzer lines and the EEPROM supply are switched
//! off; P0.16 and P0.17 stay high, as MeshCore and ZephCore leave them.
//!
//! # NFC pins and the UICR
//!
//! The firmware never writes the UICR. Nothing here uses the NFC pins (P0.09, P0.10); ZephCore's
//! `nfct-pins-as-gpios` is not reproduced.

#[cfg(feature = "gps")]
use em_app::gps::GpsCaps;
use em_radio::lr1110::{Lr1110Config, RfSwitchConfig};
use em_radio::{LoraChipKind, LoraHwCaps, PaMode, Tcxo};
use embassy_nrf::gpio::{Level, Output, OutputDrive};
use embassy_nrf::saadc::Input as SaadcInput;
use embermesh::ext::battery_curve::OCV_GENERIC;
use heapless::Vec;

use crate::board::{
    BatteryHw, BatterySpec, BoardDef, BoardParts, BoardSpec, Leds, LoraPins, WakePin, park,
    park_raw,
};
#[cfg(feature = "gps")]
use crate::chip::gps::GpsHw;
use crate::chip::{ChipParts, WiredParts, chip_parts};

/// The Elecrow ThinkNode M3.
#[derive(Debug)]
pub struct ElecrowThinkNodeM3;

/// The highest LR1110 setting, dBm: the high-power PA's maximum.
pub const MAX_TX_DBM: i8 = 22;

/// The ThinkNode M3's description.
pub static SPEC: BoardSpec = BoardSpec {
    name: "elecrow_thinknode_m3",
    // CONFIG_ZEPHCORE_BOARD_NAME.
    manufacturer: "ThinkNode M3",
    lora: LoraHwCaps {
        chip: LoraChipKind::Lr1110,
        // 3.3 V, not the devicetree's 1.8 V (see the module doc); 5 ms start-up.
        tcxo: Some(Tcxo {
            mv: 3300,
            startup_us: 5000,
        }),
        // The RF switch is on the LR1110's DIO5 and DIO6 (`Lr1110Config::rf_switch`).
        dio2_rf_switch: false,
        rx_tx_enable_pins: false,
        max_power_dbm: MAX_TX_DBM,
        // ZephCore's `lr11xx_hw_init` selects the DC-DC regulator.
        regulator_dcdc: true,
        pa_mode: PaMode::Table,
    },
    // AIN3 = P0.05, vbat-mv-multiplier = 7236; the divider is always connected.
    battery: Some(BatterySpec {
        mult: 7236,
        enable: None,
    }),
    ext_flash: None,
    // ZephCore has no lora-tx-led on this board.
    radio_led: false,
    hb_led: true,
    // No board battery curve: ZephCore's default, `battery_curve_default.ocv_mv[0]`.
    battery_full_mv: OCV_GENERIC[0],
    // `user_button`: P0.12, GPIO_PULL_UP | GPIO_ACTIVE_LOW.
    wake_button: Some(WakePin {
        port: 0,
        pin: 12,
        active_high: false,
    }),
    display: None,
    // `&reg1`: NRF5X_REG_MODE_DCDC.
    nrf_dcdc_reg1: true,
    xtal: None,
    // reset-gpios = <&gpio1 10 GPIO_ACTIVE_LOW>.
    lora_nreset: (1, 10),
    // System OFF, after `gps::shutdown`: the three LEDs off (high) and their supply (P0.29) off,
    // the GNSS standby, TX and supply lines low (again here, in case the GPS task never ran),
    // the buzzer lines low and the EEPROM supply off. P0.16 and P0.17 stay high. P0.02 and P0.03
    // are already low. The GPIO latch keeps a level through System OFF.
    off_pins: &[
        (1, 3, Level::High),
        (1, 1, Level::High),
        (1, 5, Level::High),
        (0, 29, Level::Low),
        (0, 21, Level::Low),
        (0, 22, Level::Low),
        (0, 14, Level::Low),
        (0, 23, Level::Low),
        (1, 4, Level::Low),
        (1, 2, Level::Low),
        (0, 7, Level::Low),
    ],
    hibernate_keep: &[],
    default_tx_dbm: None,
    lr2021: None,
    // target.cpp's RF switch table and ZephCore's `rfsw-*`, DIO5 = bit 0, DIO6 = bit 1. RX
    // boosted (`rx-boosted`); PA: high power, VBAT supply, duty cycle 4, hpSel 7 (ZephCore
    // `lr11xx_lora.c`).
    lr1110: Some(Lr1110Config {
        rf_switch: RfSwitchConfig {
            enable: 0x03,
            standby: 0x00,
            rx: 0x01,
            tx: 0x03,
            tx_hp: 0x02,
            tx_hf: 0x00,
            gnss: 0x00,
            wifi: 0x00,
        },
        rx_boosted: true,
        pa_duty_cycle: 4,
        pa_hp_sel: 7,
    }),
};

// The high-power PA's maximum; the driver refuses anything above.
const _: () = assert!(SPEC.lora.max_power_dbm == 22);

impl BoardDef for ElecrowThinkNodeM3 {
    const SPEC: BoardSpec = SPEC;

    fn take(p: embassy_nrf::Peripherals) -> (BoardParts, ChipParts) {
        // No UICR write (see the module doc). The LEDs are active low, the default. P0.25 is
        // left as reset: see the module doc.
        let green = Output::new(p.P1_03, Level::High, OutputDrive::Standard); // off

        let mut parked = Vec::new();
        // The supplies ZephCore and MeshCore keep on: LEDs, KEY, battery, EEPROM.
        park(&mut parked, p.P0_29.into(), Level::High);
        park(&mut parked, p.P0_16.into(), Level::High);
        park(&mut parked, p.P0_17.into(), Level::High);
        park(&mut parked, p.P0_07.into(), Level::High);
        // The buzzer and both of its enables: silent.
        park(&mut parked, p.P0_23.into(), Level::Low);
        park(&mut parked, p.P1_04.into(), Level::Low);
        park(&mut parked, p.P1_02.into(), Level::Low);
        // The GNSS supply.
        park(&mut parked, p.P0_14.into(), Level::High);
        // The parked list is full here: the rest are plain register writes, which also hold.
        // The GNSS's command input, at the UART's idle level.
        park_raw(0, 22, Level::High);
        // The red and blue LEDs off.
        park_raw(1, 1, Level::High);
        park_raw(1, 5, Level::High);
        // Accelerometer and temperature-humidity supplies: off, nothing reads them.
        park_raw(0, 2, Level::Low);
        park_raw(0, 3, Level::Low);

        // The GNSS in standby; with `gps` the GPS task owns the standby line.
        #[cfg(not(feature = "gps"))]
        park_raw(0, 21, Level::Low);
        #[cfg(feature = "gps")]
        let gps = Some(GpsHw {
            uarte: p.UARTE0,
            timer: p.TIMER1,
            ppi_a: p.PPI_CH0,
            ppi_b: p.PPI_CH1,
            ppi_group: p.PPI_GROUP0,
            // GNSS TX -> nRF P0.20.
            rx: p.P0_20.into(),
            // GPS_EN, not a supply switch: high = run, low = standby.
            rail: Output::new(p.P0_21, Level::Low, OutputDrive::Standard),
            rail_active_low: false,
            rail_raw: (0, 21),
            // P0.25 is never driven.
            reset: None,
            reset_active_low: false,
            reset_raw: None,
            wake_pulse: None,
            // The module stays powered in standby.
            caps: GpsCaps {
                standby_keeps_state: true,
            },
            baud: embassy_nrf::uarte::Baudrate::Baud9600,
        });

        let lora = LoraPins {
            spi: crate::chip::LoraSpi::Spim2(p.SPI2),
            sck: p.P1_13.into(),
            miso: p.P1_15.into(),
            mosi: p.P1_14.into(),
            nss: p.P1_12.into(),
            reset: p.P1_10.into(),
            busy: p.P1_11.into(),
            // DIO9, the LR1110's interrupt line (pulled down by the driver setup).
            dio1: p.P1_08.into(),
            rx_en: None,
            tx_en: None,
            lna_bypass: None,
        };
        let battery = BatteryHw {
            spec: SPEC.battery.expect("the ThinkNode M3 measures its battery"),
            ain: p.P0_05.degrade_saadc(),
            enable: None,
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
            // The I2C sensors are not used.
            #[cfg(all(feature = "env-sensors", feature = "nrf52840"))]
            env_i2c: None,
        };
        // QSPI stays unclaimed: no external flash.
        (board, chip_parts!(p, None, WiredParts { usbd: p.USBD }))
    }
}
