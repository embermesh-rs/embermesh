//! RAK3401 + RAK13302 "RAK WisMesh 1W Booster": nRF52840, SX1262 and the SKY66122 1 W PA/LNA.
//!
//! Every value is checked against ZephCore's `boards/nrf52840/rak3401_1watt` devicetree
//! (`rak3401_1watt.dts`, `-pinctrl.dtsi`, `board.conf`) and upstream MeshCore's `variants/rak3401`:
//!
//! | function | pin |
//! |---|---|
//! | LoRa SPIM2 | SCK P0.03, MOSI P0.30, MISO P0.29 |
//! | NSS / NRESET / BUSY / DIO1 | P0.26 / P0.04 / P0.09 (NFC1) / P0.10 (NFC2, pulled down) |
//! | RF switch | DIO2 drives the SKY66122 CTX (no MCU lines) |
//! | FEM enable (CSD + CPS) | `SX126X_POWER_EN` P0.21, held high |
//! | 3V3_S rail and the PA's 5 V boost | WB_IO2 P1.02, held high for the whole run |
//! | battery | AIN3 = P0.05, no switch, `mV = raw * 6259 / 4096` |
//! | LEDs (active high) | green P1.03 = `lora-tx-led`, blue P1.04 = `led0` |
//! | QSPI | disabled: its pins are the LoRa SPI bus |
//! | WisBlock UART (`uart0`, ZephCore's GPS port) | P0.16 TX, P0.15 RX: the RS-232 bridge (feature `rs232-bridge`) |
//!
//! # TX power (safety)
//!
//! The SX1262 output feeds a ~1 W PA, so the chip power setting is the product's power. ZephCore
//! ships this board with the Kconfig defaults `ZEPHCORE_DEFAULT_TX_POWER_DBM` = 22 and
//! `ZEPHCORE_MAX_TX_POWER_DBM` = 22 (`board.conf` sets neither), upstream MeshCore with
//! `LORA_TX_POWER=22`, `SX126X_CURRENT_LIMIT=140`. EmberMesh matches that exactly: the board's
//! `max_power_dbm` is 22, so `set tx` and the companion's set-tx-power are clamped to it
//! ([`em_app::RadioCtlAdapter`]) and the driver refuses anything above it. The request maps to
//! the SX1262 as ZephCore's table does ([`em_radio`] `pa_setting`): 22 dBm is `SetPaConfig`
//! (paDutyCycle 4, hpMax 7, SX1262, LUT 1), `SetTxParams` power 22, OCP 0x38 (140 mA). The
//! module's 30 dBm output is that 22 dBm drive through the SKY66122's gain.
//!
//! # NFC pins
//!
//! BUSY and DIO1 sit on the NFC pins P0.09 and P0.10, which are plain GPIOs only when
//! `UICR.NFCPINS` is 0. `take` programs it (no erase) and resets once if it is not. `embassy-nrf`
//! does not expose those two pins without its `nfc-pins-as-gpio` feature (which would rewrite
//! the UICR of every board), so they are made from their pin numbers.

use em_radio::{LoraChipKind, LoraHwCaps, PaMode, Tcxo};
use embassy_nrf::gpio::{AnyPin, Level, Output, OutputDrive};
use embassy_nrf::saadc::Input;
use embermesh::ext::battery_curve::OCV_GENERIC;
use heapless::Vec;

use crate::board::{
    BatteryHw, BatterySpec, BoardDef, BoardParts, BoardSpec, Leds, LoraPins, park,
    set_leds_active_high,
};
use crate::chip::{ChipParts, WiredParts, chip_parts, uicr};

/// The RAK3401 + RAK13302 1 W board.
#[derive(Debug)]
pub struct Rak3401OneWatt;

/// The highest SX1262 setting ZephCore (and upstream MeshCore) commands on this board, dBm.
/// Anything above this overdrives the 1 W PA.
pub const MAX_TX_DBM: i8 = 22;

/// The board's description.
pub static SPEC: BoardSpec = BoardSpec {
    name: "rak3401_1w",
    // CONFIG_ZEPHCORE_BOARD_NAME.
    manufacturer: "RAK 3401",
    lora: LoraHwCaps {
        chip: LoraChipKind::Sx1262,
        // dio3-tcxo-voltage = SX126X_DIO3_TCXO_1V8, tcxo-power-startup-delay-ms = 5.
        tcxo: Some(Tcxo {
            mv: 1800,
            startup_us: 5000,
        }),
        // dio2-tx-enable: DIO2 drives the SKY66122 CTX.
        dio2_rf_switch: true,
        rx_tx_enable_pins: false,
        max_power_dbm: MAX_TX_DBM,
        // No `regulator-ldo` property: Zephyr's sx126x driver uses the DC-DC.
        regulator_dcdc: true,
        pa_mode: PaMode::Table,
    },
    // AIN3 = P0.05, 150K + 150K divider, vbat-mv-multiplier = 6259; no enable switch.
    battery: Some(BatterySpec {
        mult: 6259,
        enable: None,
    }),
    ext_flash: None,
    // lora-tx-led = green, led0 = blue.
    radio_led: true,
    hb_led: true,
    // No board battery curve: ZephCore's default, `battery_curve_default.ocv_mv[0]`.
    battery_full_mv: OCV_GENERIC[0],
    // The devicetree has no user button.
    wake_button: None,
    display: None,
    // `&reg1 { regulator-initial-mode = <NRF5X_REG_MODE_DCDC>; }` (rak3401_1watt.dts).
    nrf_dcdc_reg1: true,
    xtal: None,
    // NRESET P0.04.
    lora_nreset: (0, 4),
    // ZephCore's power-off leaves `3V3_S` (P1.02, which also feeds the PA's 5 V boost) and the
    // FEM enable (P0.21) on. EmberMesh drives both low for System OFF: measured on battery,
    // 9.73 mA with them on and about 249 uA with them off (2026-11-26). Boot sets both high again.
    // The LEDs (green P1.03, blue P1.04) go off too (active high: the LED task cannot run once the
    // executor halts, so a lit LED would stay lit).
    off_pins: &[
        (0, 21, Level::Low),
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

// A board cap above ZephCore's would overdrive the PA: fail the build, not the hardware.
const _: () = assert!(SPEC.lora.max_power_dbm == 22);

impl BoardDef for Rak3401OneWatt {
    const SPEC: BoardSpec = SPEC;

    fn take(p: embassy_nrf::Peripherals) -> (BoardParts, ChipParts) {
        // P0.09 / P0.10 must be GPIOs before BUSY and DIO1 can work. May reset once.
        uicr::ensure_nfc_pins_gpio();

        set_leds_active_high();
        let heartbeat = Output::new(p.P1_04, Level::Low, OutputDrive::Standard); // blue, off
        let radio = Output::new(p.P1_03, Level::Low, OutputDrive::Standard); // green, off

        // 3V3_S rail first (it also feeds the PA's 5 V boost; never switched off), then the FEM
        // enable. ZephCore gives the FEM rail 10 ms to settle; the radio reset adds more.
        let mut parked = Vec::new();
        park(&mut parked, p.P1_02.into(), Level::High);
        park(&mut parked, p.P0_21.into(), Level::High);
        // 10 ms at 64 MHz.
        cortex_m::asm::delay(640_000);

        // SAFETY: the HAL only exposes P0.09 and P0.10 with its `nfc-pins-as-gpio` feature, so
        // no other driver or `Peri` owns them; these are their only handles. 9 and 10 are
        // port 0 pins 9 and 10.
        #[allow(unsafe_code)]
        let (busy, dio1) = unsafe { (AnyPin::steal(9), AnyPin::steal(10)) };
        let lora = LoraPins {
            spi: crate::chip::LoraSpi::Spim2(p.SPI2),
            sck: p.P0_03.into(),
            miso: p.P0_29.into(),
            mosi: p.P0_30.into(),
            nss: p.P0_26.into(),
            reset: p.P0_04.into(),
            busy,
            dio1,
            rx_en: None,
            tx_en: None,
            lna_bypass: None,
        };
        let battery = BatteryHw {
            spec: SPEC.battery.expect("the RAK3401 measures its battery"),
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
            // RAK3401: the RAK12500 GPS (WisBlock slot) would be built here as a `GpsHw`.
            #[cfg(feature = "gps")]
            gps: None,
            // The WisBlock UART (ZephCore's `uart0`, which it gives to a GPS module): P0.16 TX,
            // P0.15 RX.
            #[cfg(all(feature = "rs232-bridge", feature = "nrf52840"))]
            bridge_uart: Some(crate::chip::bridge_uart::BridgeUartHw {
                uarte: p.UARTE0,
                timer: p.TIMER1,
                ppi_a: p.PPI_CH0,
                ppi_b: p.PPI_CH1,
                ppi_group: p.PPI_GROUP0,
                tx: p.P0_16.into(),
                rx: p.P0_15.into(),
                rx_raw: (0, 15),
            }),
            // No environment-sensor bus.
            #[cfg(all(feature = "env-sensors", feature = "nrf52840"))]
            env_i2c: None,
        };
        // QSPI stays unclaimed: its pins are the LoRa bus.
        (board, chip_parts!(p, None, WiredParts { usbd: p.USBD }))
    }
}
