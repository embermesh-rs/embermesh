//! RAK WisMesh Tag (nRF52840 and SX1262, AT6558R GNSS, sealed card-sized tracker). No screen,
//! no QSPI flash, no environment sensors.
//!
//! **Untested on hardware.** Every value is taken from ZephCore's
//! `boards/nrf52840/rak_wismesh_tag` (`rak_wismesh_tag.dts`, `-pinctrl.dtsi`, `board.conf`,
//! `battery_curve.c`), checked against upstream MeshCore's `variants/rak_wismesh_tag`
//! (`platformio.ini`, `RAKWismeshTagBoard.h`, `target.cpp`), Meshtastic's `rak_wismeshtag`
//! variant and the OTAFIX bootloader's `boards/wismesh_tag`. Where they disagree, ZephCore is
//! followed (below).
//!
//! The bootloader's Board-ID is `WisMesh-Tag`, but its drive is labelled `RAK4631`. The tools
//! go by the Board-ID; the label says nothing about which board is attached.
//!
//! | function | pin |
//! |---|---|
//! | LoRa SPIM2 | SCK P1.11, MOSI P1.12, MISO P1.13 |
//! | NSS / NRESET / BUSY / DIO1 | P1.10 / P1.06 / P1.14 / P1.15 (pulled down) |
//! | RF switch | DIO2 drives it (no MCU lines) |
//! | SX1262 power enable | P1.05, held high, 10 ms settle |
//! | board power enable | P0.12, held high (below) |
//! | TCXO | DIO3 at 1.8 V, 5 ms start-up |
//! | battery | AIN3 = P0.05, no switch, `mV = raw * 5973 / 4096` |
//! | LEDs (active high) | green P1.03 = `led0` and `lora-tx-led`, blue P1.04 off |
//! | user button | P0.09 (NFC1), pulled up, low when pressed; only when NFCPINS already allows |
//! | buzzer | P0.21, parked low |
//! | GNSS AT6558R (feature `gps`) | UART0 RX P0.15 (TX P0.16 undriven), 9600, enable P1.02 active high |
//! | I2C (LIS2DH accelerometer) | SDA P0.25, SCL P0.24: not used |
//!
//! P1.02 is the 3V3 peripheral rail: it supplies the GNSS and the accelerometer. The GPS task
//! owns it; without `gps` (the KISS and tool images) it is parked low.
//!
//! # Differences between the sources
//!
//! * P0.12: ZephCore holds it high as the board power enable. MeshCore names it `PIN_PWR_EN` and
//!   also `PIN_BUTTON2`, and never drives it; Meshtastic names it a second button. ZephCore is
//!   followed.
//! * P1.02: ZephCore switches it with the GPS. MeshCore raises it at boot; Meshtastic says not
//!   to use it to save GPS power. ZephCore is followed.
//! * TCXO: 1.8 V in all three (the RAK4631's ZephCore value is 3.3 V).
//! * Battery multiplier: ZephCore measured 5973 on hardware. MeshCore computes 6161 and
//!   Meshtastic uses 1.73 with a 3.0 V reference, which is 5190 at full scale 3.0 V.
//! * Full battery: ZephCore's board curve starts at 4160 mV; only that top point is used here.
//! * The manufacturer string is `RAK WisMesh Tag` (ZephCore and MeshCore).
//!
//! # NFC pins and the button
//!
//! The button is on P0.09, an NFC pin, exactly as on the RAK4631 ([`super::rak4631`]): the
//! firmware never writes the UICR on this board, and the button is used (and wakes the node from
//! System OFF) only if `UICR.NFCPINS` already leaves the pin a GPIO.

#[cfg(feature = "gps")]
use em_app::gps::GpsCaps;
use em_radio::{LoraChipKind, LoraHwCaps, PaMode, Tcxo};
use embassy_nrf::gpio::{Level, Output, OutputDrive};
use embassy_nrf::saadc::Input;
use heapless::Vec;

use crate::board::{
    BatteryHw, BatterySpec, BoardDef, BoardParts, BoardSpec, Leds, LoraPins, WakePin, park,
    set_leds_active_high,
};
#[cfg(feature = "gps")]
use crate::chip::gps::GpsHw;
use crate::chip::{ChipParts, WiredParts, chip_parts};

/// The RAK WisMesh Tag.
#[derive(Debug)]
pub struct RakWismeshTag;

/// The highest SX1262 setting, dBm: the chip's own maximum (no external PA).
pub const MAX_TX_DBM: i8 = 22;

/// ZephCore's battery multiplier (`vbat-mv-multiplier`), measured on hardware.
pub const BATTERY_MULT: u32 = 5973;

/// The WisMesh Tag's description.
pub static SPEC: BoardSpec = BoardSpec {
    name: "rak_wismesh_tag",
    // CONFIG_ZEPHCORE_BOARD_NAME.
    manufacturer: "RAK WisMesh Tag",
    lora: LoraHwCaps {
        chip: LoraChipKind::Sx1262,
        // dio3-tcxo-voltage = SX126X_DIO3_TCXO_1V8, tcxo-power-startup-delay-ms = 5.
        tcxo: Some(Tcxo {
            mv: 1800,
            startup_us: 5000,
        }),
        // dio2-tx-enable.
        dio2_rf_switch: true,
        // No `rx-enable-gpios` (P1.05 is the radio's power enable).
        rx_tx_enable_pins: false,
        max_power_dbm: MAX_TX_DBM,
        // No `regulator-ldo` property: Zephyr's sx126x driver uses the DC-DC.
        regulator_dcdc: true,
        pa_mode: PaMode::Table,
    },
    // AIN3 = P0.05, no enable switch.
    battery: Some(BatterySpec {
        mult: BATTERY_MULT,
        enable: None,
    }),
    // ZephCore disables the QSPI: there is no flash.
    ext_flash: None,
    // led0 and lora-tx-led are the same LED (green).
    radio_led: true,
    hb_led: true,
    // ZephCore's board curve, `ocv_rak_wismesh_tag[0]`.
    battery_full_mv: 4160,
    // sw0 = user_button: P0.09, GPIO_PULL_UP | GPIO_ACTIVE_LOW. Used only while `UICR.NFCPINS`
    // has the pin as a GPIO (`board::usable_wake_button`).
    wake_button: Some(WakePin {
        port: 0,
        pin: 9,
        active_high: false,
    }),
    display: None,
    // `&reg1 { regulator-initial-mode = <NRF5X_REG_MODE_DCDC>; }`.
    nrf_dcdc_reg1: true,
    xtal: None,
    // reset-gpios = <&gpio1 6 GPIO_ACTIVE_LOW>.
    lora_nreset: (1, 6),
    // System OFF, after `gps::shutdown`: the radio's power enable, the 3V3 peripheral rail and
    // the board power enable go low, or the GPIO latch keeps them on; and the LEDs off (the LED
    // task cannot run once the executor halts).
    off_pins: &[
        (1, 5, Level::Low),
        (1, 2, Level::Low),
        (0, 12, Level::Low),
        (1, 3, Level::Low),
        (1, 4, Level::Low),
    ],
    // P0.12 is the board power enable, and may feed the chip that waits.
    hibernate_keep: &[(0, 12)],
    // ZephCore's default TX power (no `CONFIG_ZEPHCORE_DEFAULT_TX_POWER_DBM` in `board.conf`).
    default_tx_dbm: None,
    // An SX1262 board.
    lr2021: None,
    lr1110: None,
};

// The SX1262's own maximum; anything above is refused by the driver anyway.
const _: () = assert!(SPEC.lora.max_power_dbm == 22);

impl BoardDef for RakWismeshTag {
    const SPEC: BoardSpec = SPEC;

    fn take(p: embassy_nrf::Peripherals) -> (BoardParts, ChipParts) {
        // No `uicr::ensure_nfc_pins_gpio()`: the UICR is left as it is (see the module doc).
        set_leds_active_high();
        let led = Output::new(p.P1_03, Level::Low, OutputDrive::Standard); // green, off

        // Board power first, then the SX1262 power enable; 10 ms for the rails to settle before
        // the radio reset.
        let mut parked = Vec::new();
        park(&mut parked, p.P0_12.into(), Level::High);
        park(&mut parked, p.P1_05.into(), Level::High);
        // 10 ms at 64 MHz.
        cortex_m::asm::delay(640_000);
        park(&mut parked, p.P1_04.into(), Level::Low); // blue LED, off
        park(&mut parked, p.P0_21.into(), Level::Low); // buzzer, silent

        // The 3V3 peripheral rail (GNSS and accelerometer) is off; with `gps` the GPS task
        // owns it.
        #[cfg(not(feature = "gps"))]
        park(&mut parked, p.P1_02.into(), Level::Low);
        #[cfg(feature = "gps")]
        let gps = Some(GpsHw {
            uarte: p.UARTE0,
            timer: p.TIMER1,
            ppi_a: p.PPI_CH0,
            ppi_b: p.PPI_CH1,
            ppi_group: p.PPI_GROUP0,
            // GNSS TX -> nRF P0.15. The MCU's own TX, P0.16, is left undriven: the module takes
            // no commands, and a high level into an unpowered module would back-feed it.
            rx: p.P0_15.into(),
            // The 3V3 peripheral rail, active high.
            rail: Output::new(p.P1_02, Level::Low, OutputDrive::Standard),
            rail_active_low: false,
            rail_raw: (1, 2),
            reset: None,
            reset_active_low: false,
            reset_raw: None,
            wake_pulse: None,
            // Every standby is a full power-off.
            caps: GpsCaps {
                standby_keeps_state: false,
            },
            baud: embassy_nrf::uarte::Baudrate::Baud9600,
        });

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
            spec: SPEC.battery.expect("the WisMesh Tag measures its battery"),
            ain: p.P0_05.degrade_saadc(),
            enable: None,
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
            // No environment sensors: the only I2C device is the accelerometer.
            #[cfg(all(feature = "env-sensors", feature = "nrf52840"))]
            env_i2c: None,
        };
        (board, chip_parts!(p, None, WiredParts { usbd: p.USBD }))
    }
}
