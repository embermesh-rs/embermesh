//! Seeed Wio Tracker L1 (nRF52840 and SX1262, L76KB GNSS, 2 MB QSPI flash, SH1106 OLED and
//! joystick). The L1 Pro is the same board in a case. Headless here: the OLED is not driven.
//!
//! **Untested on hardware.** Every value is taken from ZephCore's `boards/nrf52840/wio_tracker_l1`
//! (`board.overlay` over Zephyr's `boards/seeed/wio_tracker_l1`, `board.conf`,
//! `battery_curve.c`), checked against upstream MeshCore's `variants/wio-tracker-l1`
//! (`variant.h`, `variant.cpp`, `WioTrackerL1Board.{h,cpp}`, `platformio.ini`), Meshtastic's
//! `seeed_wio_tracker_L1` variant and the OTAFIX bootloader's `boards/wio_tracker_l1`. Where they
//! disagree, ZephCore is followed (below).
//!
//! **Not the Wio Tracker L1 1W** (`L1 Pro 1W`), a different product: its radio and 1 W PA are
//! powered from P0.14 and it has no RXEN line on P1.08. Its stock bootloader reports the same
//! identity, so the tools cannot tell the two apart. Do not flash it with these images.
//!
//! | function | pin |
//! |---|---|
//! | LoRa SPIM2 | SCK P0.30, MISO P0.03, MOSI P0.28 |
//! | NSS / NRESET / BUSY / DIO1 | P1.14 / P1.07 / P1.10 / P0.07 (DIO1 pulled down) |
//! | RF switch RXEN | P1.08, active high: high only while receiving (TX side: DIO2) |
//! | TCXO | DIO3 at 1.8 V, 5 ms start-up |
//! | battery | AIN7 = P0.31, divider enable P0.04 high for each read, `mV = raw * 7236 / 4096` |
//! | LED (active high) | P1.01 = `led0`, heartbeat only (no radio LED, as ZephCore) |
//! | user button (wakes from System OFF) | P0.08, pulled up, low when pressed |
//! | joystick | P1.04, P0.12, P0.11, P1.03, P1.05: not used |
//! | buzzer | P1.00, parked low |
//! | SH1106 OLED (`i2c0`) | SDA P0.06, SCL P0.05: not driven (below) |
//! | GNSS L76KB (feature `gps`) | UART0 RX P0.26 (TX P0.27 held high, the idle level), 9600, WAKEUP P1.09 (high = run) |
//! | Grove I2C (`i2c1`) | SDA P1.12, SCL P1.11, always powered (feature `env-sensors`) |
//! | QSPI P25Q16H, 2 MB | SCK P0.21, CSN P0.25, IO0..3 = P0.20, P0.24, P0.22, P0.23 |
//!
//! # Differences between the sources
//!
//! * Battery multiplier: MeshCore reads with the 3.6 V reference and multiplies by 2.0, which is
//!   7200 here; Meshtastic has the same 2.0. ZephCore has 7236 (the 2:1 divider plus 0.5 % for
//!   the SAADC gain error), corrected on this board. ZephCore's is used.
//! * Battery divider enable: ZephCore raises P0.04 for each read; MeshCore and Meshtastic raise
//!   it at boot and leave it high. ZephCore is followed (`EnableMode::PerReadHigh`, 10 ms as its
//!   `ZephyrBoard` waits).
//! * LED: Zephyr's `led0` is P1.01 and it has no `lora-tx-led`, so ZephCore's `leds.radio` says
//!   the board has no radio LED; MeshCore uses the same LED for TX. ZephCore is followed. Meshtastic names a second LED on P1.00, which is the buzzer in ZephCore and MeshCore.
//! * Grove I2C: upstream Zephyr's devicetree has SDA and SCL swapped; ZephCore, MeshCore and
//!   Meshtastic agree on SDA P1.12, SCL P1.11.
//! * The manufacturer string is ZephCore's board name, `Wio Tracker L1`; MeshCore's is
//!   `Seeed Wio Tracker L1`.
//! * Full battery: ZephCore's board curve starts at 4190 mV; only that top point is used here.
//!
//! # GNSS
//!
//! The module has **no supply switch**. P1.09 is its WAKEUP input: high = run, low = standby, in
//! which the RF is off but the module stays powered and keeps its ephemeris and clock
//! (ZephCore's `board.overlay`; MeshCore's `PIN_GPS_STANDBY`). With feature `gps` the GPS task
//! drives it as its "rail" (there is no reset line), so "off" is standby and the next wake is a
//! warm start (`standby_keeps_state`). The pin has a pull-up inside the module, so it must be
//! driven low for the module to sleep: without `gps` (the KISS and tool images) it is parked low,
//! and it is driven low again before System OFF. A module in standby still draws a little current
//! whatever the firmware does.
//!
//! # OLED
//!
//! Nothing drives the SH1106. It keeps the last image it was given while it has power, so after a
//! soft reflash from firmware that used the screen it can show an old picture until the board is
//! power-cycled.

#[cfg(feature = "gps")]
use em_app::gps::GpsCaps;
use em_radio::{LoraChipKind, LoraHwCaps, PaMode, Tcxo};
use embassy_nrf::gpio::{Level, Output, OutputDrive};
use embassy_nrf::saadc::Input;
use heapless::Vec;

use crate::board::{
    BatteryHw, BatterySpec, BoardDef, BoardParts, BoardSpec, EnableMode, ExtFlashSpec, Leds,
    LoraPins, WakePin, park, park_raw, set_leds_active_high,
};
#[cfg(feature = "gps")]
use crate::chip::gps::GpsHw;
use crate::chip::{ChipParts, QspiParts, WiredParts, chip_parts};

/// The Seeed Wio Tracker L1.
#[derive(Debug)]
pub struct SeeedWioTrackerL1;

/// The highest SX1262 setting, dBm: the chip's own maximum (no external PA; MeshCore's
/// `LORA_TX_POWER=22`).
pub const MAX_TX_DBM: i8 = 22;

/// ZephCore's battery multiplier (`vbat-mv-multiplier`).
pub const BATTERY_MULT: u32 = 7236;

/// The Wio Tracker L1's description.
pub static SPEC: BoardSpec = BoardSpec {
    name: "seeed_wio_tracker_l1",
    // CONFIG_ZEPHCORE_BOARD_NAME.
    manufacturer: "Wio Tracker L1",
    lora: LoraHwCaps {
        chip: LoraChipKind::Sx1262,
        // dio3-tcxo-voltage = SX126X_DIO3_TCXO_1V8, tcxo-power-startup-delay-ms = 5.
        tcxo: Some(Tcxo {
            mv: 1800,
            startup_us: 5000,
        }),
        // dio2-tx-enable.
        dio2_rf_switch: true,
        // rx-enable-gpios = P1.08; the TX side is DIO2.
        rx_tx_enable_pins: true,
        max_power_dbm: MAX_TX_DBM,
        // No `regulator-ldo` property: Zephyr's sx126x driver uses the DC-DC.
        regulator_dcdc: true,
        pa_mode: PaMode::Table,
    },
    // AIN7 = P0.31; P0.04 high enables the divider for each read.
    battery: Some(BatterySpec {
        mult: BATTERY_MULT,
        enable: Some(EnableMode::PerReadHigh { settle_us: 10_000 }),
    }),
    // P25Q16H: jedec-id 85 60 15, 2 MB, one partition over all of it, has-dpd. ZephCore keeps
    // contacts and channels there (`common/qspi-ext.dtsi`), so an in-place upgrade needs `/ext`.
    ext_flash: Some(ExtFlashSpec {
        jedec_id: &[[0x85, 0x60, 0x15]],
        size: 0x20_0000,
        part_offset: 0,
        part_len: 0x20_0000,
        dpd_exit_us: 50,
    }),
    // led0 only: ZephCore has no lora-tx-led on this board.
    radio_led: false,
    hb_led: true,
    // ZephCore's board curve, `ocv_wio_tracker_l1[0]`.
    battery_full_mv: 4190,
    // sw0 = user_button: P0.08, GPIO_PULL_UP | GPIO_ACTIVE_LOW.
    wake_button: Some(WakePin {
        port: 0,
        pin: 8,
        active_high: false,
    }),
    // Headless (see the module doc).
    display: None,
    // Zephyr's board sets `&reg1` to DC-DC (MeshCore `NRF52BoardDCDC`).
    nrf_dcdc_reg1: true,
    xtal: None,
    // reset-gpios = <&gpio1 7 GPIO_ACTIVE_LOW>.
    lora_nreset: (1, 7),
    // System OFF, after `gps::shutdown`: RXEN low (the radio's sleep lowers it, but not if the
    // radio stopped mid-receive), the LED off (the LED task cannot run once the executor halts),
    // the battery divider off, and the GNSS in standby (again here, in case the GPS task never
    // ran: a released WAKEUP pin is pulled up, which wakes the module).
    off_pins: &[
        (1, 8, Level::Low),
        (1, 1, Level::Low),
        (0, 4, Level::Low),
        (1, 9, Level::Low),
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

impl BoardDef for SeeedWioTrackerL1 {
    const SPEC: BoardSpec = SPEC;

    fn take(p: embassy_nrf::Peripherals) -> (BoardParts, ChipParts) {
        // No UICR write.
        set_leds_active_high();
        let led = Output::new(p.P1_01, Level::Low, OutputDrive::Standard); // off

        // RXEN low before anything else: the RF switch must not sit in an undefined state until
        // the radio driver takes the pin over, and the images that never build the radio (maint,
        // wipe, the fault console) keep it low.
        park_raw(1, 8, Level::Low);

        // The battery divider off until a read.
        let vbat_enable = Output::new(p.P0_04, Level::Low, OutputDrive::Standard);

        let mut parked = Vec::new();
        park(&mut parked, p.P1_00.into(), Level::Low); // buzzer, silent
        // The GNSS's command input, at the UART's idle level: the module is always powered, and a
        // floating line could pass noise to it as commands (ZephCore pulls it up).
        park(&mut parked, p.P0_27.into(), Level::High);

        // The GNSS in standby; with `gps` the GPS task owns WAKEUP.
        #[cfg(not(feature = "gps"))]
        park(&mut parked, p.P1_09.into(), Level::Low);
        #[cfg(feature = "gps")]
        let gps = Some(GpsHw {
            uarte: p.UARTE0,
            timer: p.TIMER1,
            ppi_a: p.PPI_CH0,
            ppi_b: p.PPI_CH1,
            ppi_group: p.PPI_GROUP0,
            // GNSS TX -> nRF P0.26.
            rx: p.P0_26.into(),
            // GNSS_WAKEUP, not a supply switch: high = run, low = standby (see the module doc).
            rail: Output::new(p.P1_09, Level::Low, OutputDrive::Standard),
            rail_active_low: false,
            rail_raw: (1, 9),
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
            sck: p.P0_30.into(),
            miso: p.P0_03.into(),
            mosi: p.P0_28.into(),
            nss: p.P1_14.into(),
            reset: p.P1_07.into(),
            busy: p.P1_10.into(),
            dio1: p.P0_07.into(),
            // Driven low above; the radio driver raises it while receiving.
            rx_en: Some(p.P1_08.into()),
            tx_en: None,
            lna_bypass: None,
        };
        let battery = BatteryHw {
            spec: SPEC
                .battery
                .expect("the Wio Tracker L1 measures its battery"),
            ain: p.P0_31.degrade_saadc(),
            enable: Some(vbat_enable),
        };
        let qspi = QspiParts {
            qspi: p.QSPI,
            sck: p.P0_21.into(),
            csn: p.P0_25.into(),
            io0: p.P0_20.into(),
            io1: p.P0_24.into(),
            io2: p.P0_22.into(),
            io3: p.P0_23.into(),
            jedec: SPEC
                .ext_flash
                .expect("the Wio Tracker L1 has an external flash")
                .jedec_id,
        };
        let board = BoardParts {
            spec: &SPEC,
            lora,
            leds: Leds {
                heartbeat: Some(led),
                radio: None,
                shared: false,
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
            // The Grove header: SDA P1.12, SCL P1.11.
            #[cfg(all(feature = "env-sensors", feature = "nrf52840"))]
            env_i2c: Some(crate::chip::env_i2c::EnvI2cHw {
                twim: p.TWISPI0,
                sda: p.P1_12.into(),
                scl: p.P1_11.into(),
            }),
        };
        (
            board,
            chip_parts!(p, Some(qspi), WiredParts { usbd: p.USBD }),
        )
    }
}
