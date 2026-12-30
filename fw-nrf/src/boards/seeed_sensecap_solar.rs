//! Seeed SenseCAP Solar Node P1 (nRF52840 and SX1262 on a XIAO-style core, L76KB GNSS, 2 MB QSPI
//! flash, no screen).
//!
//! **Untested on hardware.** Every value is taken from ZephCore's `boards/nrf52840/sensecap_solar`
//! (`sensecap_solar_nrf52840.dts`, `-pinctrl.dtsi`, `board.overlay`, `board.conf`), checked
//! against upstream MeshCore's `variants/sensecap_solar` (`variant.h`, `variant.cpp`,
//! `SenseCapSolarBoard.{h,cpp}`, `platformio.ini`) and Meshtastic's `seeed_solar_node`
//! `variant.h`. Where they disagree, ZephCore is followed (below), except the battery
//! multiplier, which is MeshCore's.
//!
//! | function | pin |
//! |---|---|
//! | LoRa SPIM2 | SCK P1.13, MISO P1.14, MOSI P1.15 |
//! | NSS / NRESET / BUSY / DIO1 | P0.04 / P0.28 / P0.29 / P0.03 (DIO1 pulled down) |
//! | RF switch RXEN (`LORA_SW`) | P0.05, active high: high only while receiving (TX side: DIO2) |
//! | TCXO | DIO3 at 1.8 V, 5 ms start-up |
//! | battery | AIN7 = P0.31, divider enable P0.14 held low, `mV = raw * 10800 / 4096` |
//! | LEDs (active high) | white P0.15 = `led0`, blue P0.19 = `lora-tx-led` |
//! | user button (wakes from System OFF) | P1.01, pulled up, low when pressed |
//! | second button (aux / touch) | P1.07, not used |
//! | GNSS L76KB (feature `gps`) | UART0 RX P1.12 (TX P1.11 undriven), 9600, enable P1.05 active high |
//! | GNSS reset / WAKEUP (standby) | P1.03 (left undriven) / P0.02 (high = run) |
//! | Grove I2C (`i2c0`) | SDA P0.09, SCL P0.10: the NFC pins, not used (below) |
//! | QSPI P25Q16H, 2 MB | SCK P0.21, CSN P0.25, IO0..3 = P0.20, P0.24, P0.22, P0.23 |
//!
//! The radio, battery, RXEN and QSPI pins are the XIAO nRF52840's with the Wio-SX1262
//! ([`super::xiao_nrf52840`]).
//!
//! # Differences between the sources
//!
//! * Battery multiplier: MeshCore reads with the 3.0 V reference and multiplies by 3.0
//!   (`ADC_MULTIPLIER`), which is `3600 * 3.0 = 10800` at this firmware's 3.6 V full scale.
//!   ZephCore has 10854 (the same 3:1 divider plus 0.5 % for the SAADC gain error); Meshtastic
//!   has 3.3 with a 3.3 V reference. MeshCore's is used.
//! * Battery divider enable: ZephCore makes P0.14 an active-low `regulator-fixed`; MeshCore drives
//!   it low in `begin()` and before every read and never raises it while running. It is held low
//!   here, as on the XIAO (`EnableMode::AlwaysOnLow`).
//! * LED names: ZephCore and MeshCore call P0.15 white and P0.19 blue (MeshCore's TX LED);
//!   Meshtastic calls P0.19 green and P0.15 blue. ZephCore's roles are used: white heartbeat,
//!   blue radio activity. ZephCore dims the white heartbeat to 10 % with PWM0; here it is a plain
//!   GPIO, at full brightness.
//! * GNSS reset P1.03: only ZephCore drives it, as an active-high line (`gps-reset`,
//!   `GPIO_ACTIVE_HIGH`); MeshCore and Meshtastic leave it alone, and the polarity is
//!   unconfirmed. It is left undriven here (not configured, so it floats at its reset state).
//! * The manufacturer string is ZephCore's board name, `SenseCAP Solar`; MeshCore's is
//!   `Seeed SenseCap Solar`.
//! * Full battery: ZephCore's board curve (`ocv_sensecap_solar`) starts at 4200 mV; only that
//!   top point is used here.
//!
//! # GNSS
//!
//! With feature `gps` the GPS task owns the module's enable (P1.05) and its WAKEUP line (P0.02),
//! which MeshCore (`PIN_GPS_STANDBY`) and ZephCore (`gps-wakeup`) hold high while the module runs
//! and low in standby. The GPS task's reset line is that WAKEUP pin, active low: on power-up it is
//! low ("asserted") for 10 ms after the enable and then high, and on power-down it goes low
//! before the enable is cut, so it never drives a high level into an unpowered module. The
//! module's own reset (P1.03) is left undriven. Without `gps` (the KISS and tool images) the
//! enable and WAKEUP are parked low: the module is off.
//!
//! # NFC pins and the UICR
//!
//! The Grove I2C header is on P0.09 and P0.10, the NFC pins. ZephCore sets `nfct-pins-as-gpios`
//! in the UICR; this firmware never writes the UICR, and `embassy-nrf` exposes those pins only
//! with a feature that writes it. So no environment sensor is read on this board.

#[cfg(feature = "gps")]
use em_app::gps::GpsCaps;
use em_radio::{LoraChipKind, LoraHwCaps, PaMode, Tcxo};
use embassy_nrf::gpio::{Level, Output, OutputDrive};
use embassy_nrf::saadc::Input;
use heapless::Vec;

#[cfg(not(feature = "gps"))]
use crate::board::park;
use crate::board::{
    BatteryHw, BatterySpec, BoardDef, BoardParts, BoardSpec, EnableMode, ExtFlashSpec, Leds,
    LoraPins, WakePin, park_raw, set_leds_active_high,
};
#[cfg(feature = "gps")]
use crate::chip::gps::GpsHw;
use crate::chip::{ChipParts, QspiParts, WiredParts, chip_parts};

/// The Seeed SenseCAP Solar Node P1.
#[derive(Debug)]
pub struct SeeedSensecapSolar;

/// The highest SX1262 setting, dBm: the chip's own maximum (no external PA; MeshCore's
/// `LORA_TX_POWER=22`).
pub const MAX_TX_DBM: i8 = 22;

/// MeshCore's battery multiplier (`ADC_MULTIPLIER` 3.0) at the 3.6 V full scale of
/// [`BatterySpec`]: `3600 * 3`.
pub const BATTERY_MULT: u32 = 10_800;

/// The Solar Node's description.
pub static SPEC: BoardSpec = BoardSpec {
    name: "seeed_sensecap_solar",
    // CONFIG_ZEPHCORE_BOARD_NAME.
    manufacturer: "SenseCAP Solar",
    lora: LoraHwCaps {
        chip: LoraChipKind::Sx1262,
        // dio3-tcxo-voltage = SX126X_DIO3_TCXO_1V8, tcxo-power-startup-delay-ms = 5.
        tcxo: Some(Tcxo {
            mv: 1800,
            startup_us: 5000,
        }),
        // dio2-tx-enable.
        dio2_rf_switch: true,
        // rx-enable-gpios = P0.05; the TX side is DIO2.
        rx_tx_enable_pins: true,
        max_power_dbm: MAX_TX_DBM,
        // No `regulator-ldo` property: Zephyr's sx126x driver uses the DC-DC.
        regulator_dcdc: true,
        pa_mode: PaMode::Table,
    },
    // AIN7 = P0.31; P0.14 low enables the divider (see the module doc).
    battery: Some(BatterySpec {
        mult: BATTERY_MULT,
        enable: Some(EnableMode::AlwaysOnLow),
    }),
    // P25Q16H: jedec-id 85 60 15, 2 MB, one partition over all of it, has-dpd (ZephCore's
    // `qspi_flash` and `common/qspi-ext.dtsi`, the XIAO nRF52840's part on the same pins).
    // ZephCore keeps contacts and channels there, so an in-place upgrade needs `/ext`.
    ext_flash: Some(ExtFlashSpec {
        jedec_id: &[[0x85, 0x60, 0x15]],
        size: 0x20_0000,
        part_offset: 0,
        part_len: 0x20_0000,
        dpd_exit_us: 50,
    }),
    // lora-tx-led = blue, led0 = white.
    radio_led: true,
    hb_led: true,
    // ZephCore's board curve, `ocv_sensecap_solar[0]`.
    battery_full_mv: 4200,
    // sw0 = user_button: P1.01, GPIO_PULL_UP | GPIO_ACTIVE_LOW.
    wake_button: Some(WakePin {
        port: 1,
        pin: 1,
        active_high: false,
    }),
    display: None,
    // `&reg1 { regulator-initial-mode = <NRF5X_REG_MODE_DCDC>; }` (MeshCore `NRF52BoardDCDC`).
    nrf_dcdc_reg1: true,
    xtal: None,
    // reset-gpios = <&gpio0 28 GPIO_ACTIVE_LOW>.
    lora_nreset: (0, 28),
    // System OFF, after `gps::shutdown`: RXEN low (the radio's sleep lowers it, but not if the
    // radio stopped mid-receive), and both LEDs off (active high: the LED task cannot run once
    // the executor halts, so a lit LED would stay lit), as MeshCore's `powerOff`.
    off_pins: &[(0, 5, Level::Low), (0, 15, Level::Low), (0, 19, Level::Low)],
    hibernate_keep: &[],
    // ZephCore's default TX power (no `CONFIG_ZEPHCORE_DEFAULT_TX_POWER_DBM` in `board.conf`).
    default_tx_dbm: None,
    // An SX1262 board.
    lr2021: None,
    lr1110: None,
};

// The SX1262's own maximum; anything above is refused by the driver anyway.
const _: () = assert!(SPEC.lora.max_power_dbm == 22);

impl BoardDef for SeeedSensecapSolar {
    const SPEC: BoardSpec = SPEC;

    fn take(p: embassy_nrf::Peripherals) -> (BoardParts, ChipParts) {
        // No UICR write (see the module doc).
        set_leds_active_high();
        let white = Output::new(p.P0_15, Level::Low, OutputDrive::Standard); // off
        let blue = Output::new(p.P0_19, Level::Low, OutputDrive::Standard); // off

        // RXEN low before anything else: the RF switch must not sit in an undefined state until
        // the radio driver takes the pin over (it creates its output low and raises it only to
        // receive), and the images that never build the radio (maint, wipe, the fault console)
        // keep it low.
        park_raw(0, 5, Level::Low);

        // The battery divider enable low for the whole run (MeshCore `begin()`).
        let vbat_enable = Output::new(p.P0_14, Level::Low, OutputDrive::Standard);

        // Only the images without `gps` park pins (the module is off); with it the GPS task owns them.
        #[cfg(not(feature = "gps"))]
        let mut parked = Vec::new();
        #[cfg(feature = "gps")]
        let parked = Vec::new();
        // The GNSS reset (P1.03) is left undriven, as MeshCore and Meshtastic do: only ZephCore
        // drives it, and the polarity is unconfirmed.
        // The GNSS enable (P1.05) and WAKEUP (P0.02) belong to the GPS task when it is built;
        // otherwise the module stays off.
        #[cfg(not(feature = "gps"))]
        {
            park(&mut parked, p.P1_05.into(), Level::Low);
            park(&mut parked, p.P0_02.into(), Level::Low);
        }
        #[cfg(feature = "gps")]
        let gps = Some(GpsHw {
            uarte: p.UARTE0,
            timer: p.TIMER1,
            ppi_a: p.PPI_CH0,
            ppi_b: p.PPI_CH1,
            ppi_group: p.PPI_GROUP0,
            // GNSS TX -> nRF P1.12. The MCU's own TX, P1.11, is left undriven: the module takes
            // no commands, and a high level into an unpowered module would back-feed it.
            rx: p.P1_12.into(),
            // GNSS_ENABLE, active high.
            rail: Output::new(p.P1_05, Level::Low, OutputDrive::Standard),
            rail_active_low: false,
            rail_raw: (1, 5),
            // GNSS_WAKEUP (P0.02), high = run: low while the module is off and for 10 ms after
            // its enable, then high (see the module doc).
            reset: Some(Output::new(p.P0_02, Level::Low, OutputDrive::Standard)),
            reset_active_low: true,
            reset_raw: Some((0, 2)),
            wake_pulse: None,
            // No standby is used: every standby is a full power-off.
            caps: GpsCaps {
                standby_keeps_state: false,
            },
            baud: embassy_nrf::uarte::Baudrate::Baud9600,
        });

        let lora = LoraPins {
            spi: crate::chip::LoraSpi::Spim2(p.SPI2),
            sck: p.P1_13.into(),
            miso: p.P1_14.into(),
            mosi: p.P1_15.into(),
            nss: p.P0_04.into(),
            reset: p.P0_28.into(),
            busy: p.P0_29.into(),
            dio1: p.P0_03.into(),
            // Driven low above; the radio driver raises it while receiving.
            rx_en: Some(p.P0_05.into()),
            tx_en: None,
            lna_bypass: None,
        };
        let battery = BatteryHw {
            spec: SPEC.battery.expect("the Solar Node measures its battery"),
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
                .expect("the Solar Node has an external flash")
                .jedec_id,
        };
        let board = BoardParts {
            spec: &SPEC,
            lora,
            leds: Leds {
                heartbeat: Some(white),
                radio: Some(blue),
                shared: false,
            },
            battery: Some(battery),
            parked,
            #[cfg(feature = "display")]
            display: None,
            #[cfg(feature = "gps")]
            gps,
            // UARTE0 is the GPS; no free UART header.
            #[cfg(all(feature = "rs232-bridge", feature = "nrf52840"))]
            bridge_uart: None,
            // The Grove I2C header is on the NFC pins (see the module doc).
            #[cfg(all(feature = "env-sensors", feature = "nrf52840"))]
            env_i2c: None,
        };
        (
            board,
            chip_parts!(p, Some(qspi), WiredParts { usbd: p.USBD }),
        )
    }
}
