//! Seeed XIAO nRF52840 with the Wio-SX1262 and the 2 MB QSPI flash.
//!
//! Every value is checked against ZephCore's `boards/nrf52840/xiao_nrf52840` devicetree
//! (`xiao_nrf52840_nrf52840.dts`, `-pinctrl.dtsi`, `board.conf`) and the Wio-SX1262 wiring:
//!
//! | function | pin |
//! |---|---|
//! | LoRa SPIM2 | SCK P1.13, MISO P1.14, MOSI P1.15 |
//! | NSS / NRESET / BUSY / DIO1 | P0.04 / P0.28 / P0.29 / P0.03 (DIO1 pulled down) |
//! | RF switch RXEN | P0.05 (TX side: DIO2) |
//! | battery | AIN7 = P0.31, divider enable P0.14 held low, `mV = raw * 10911 / 4096` |
//! | charger | HICHG P0.13 low (100 mA) |
//! | LEDs (active low) | red P0.26 = `lora-tx-led`, blue P0.06 = `led0`, green P0.30 off |
//! | user button | P0.02 (wakes from System OFF) |
//! | QSPI P25Q16H | SCK P0.21, CSN P0.25, IO0..3 = P0.20, P0.24, P0.22, P0.23 |
//! | UART (`uart0`: D6 TX, D7 RX) | P1.11 TX, P1.12 RX: the RS-232 bridge (feature `rs232-bridge`) |

use em_radio::{LoraChipKind, LoraHwCaps, PaMode, Tcxo};
use embassy_nrf::gpio::{Level, Output, OutputDrive};
use embassy_nrf::saadc::Input;
use embermesh::ext::battery_curve::OCV_GENERIC;
use heapless::Vec;

use crate::board::{
    BatteryHw, BatterySpec, BoardDef, BoardParts, BoardSpec, EnableMode, ExtFlashSpec, Leds,
    LoraPins, WakePin, park,
};
use crate::chip::{ChipParts, QspiParts, WiredParts, chip_parts};

/// The XIAO nRF52840 board.
#[derive(Debug)]
pub struct XiaoNrf52840;

/// The XIAO's description.
pub static SPEC: BoardSpec = BoardSpec {
    name: "xiao_nrf52840",
    // CONFIG_ZEPHCORE_BOARD_NAME, which ZephyrBoard::getManufacturerName returns.
    manufacturer: "XIAO nRF52840",
    lora: LoraHwCaps {
        chip: LoraChipKind::Sx1262,
        // dio3-tcxo-voltage = SX126X_DIO3_TCXO_1V8, tcxo-power-startup-delay-ms = 5.
        tcxo: Some(Tcxo {
            mv: 1800,
            startup_us: 5000,
        }),
        // dio2-tx-enable.
        dio2_rf_switch: true,
        // rx-enable-gpios only; the TX side is DIO2.
        rx_tx_enable_pins: true,
        max_power_dbm: 22,
        // No `regulator-ldo` property: Zephyr's sx126x driver uses the DC-DC.
        regulator_dcdc: true,
        pa_mode: PaMode::Table,
    },
    battery: Some(BatterySpec {
        mult: 10911,
        // vbat_enable: regulator-always-on with an active-low enable, i.e. the pin is low.
        enable: Some(EnableMode::AlwaysOnLow),
    }),
    // P25Q16H: jedec-id 85 60 15, size 16777216 bits = 2 MB, one partition over all of it,
    // has-dpd; the release wait is the design's 50 us.
    ext_flash: Some(ExtFlashSpec {
        jedec_id: &[[0x85, 0x60, 0x15]],
        size: 0x20_0000,
        part_offset: 0,
        part_len: 0x20_0000,
        dpd_exit_us: 50,
    }),
    radio_led: true,
    hb_led: true,
    // No board battery curve: ZephCore's default, `battery_curve_default.ocv_mv[0]`.
    battery_full_mv: OCV_GENERIC[0],
    // sw0 = user_button, P0.02, pull-up, active low.
    wake_button: Some(WakePin {
        port: 0,
        pin: 2,
        active_high: false,
    }),
    display: None,
    // `&reg1 { regulator-initial-mode = <NRF5X_REG_MODE_DCDC>; }` (xiao_nrf52840_nrf52840.dts).
    nrf_dcdc_reg1: true,
    xtal: None,
    // NRESET P0.28.
    lora_nreset: (0, 28),
    // No switched rail: ZephCore's power-off only holds the LoRa NRESET low. The LEDs (blue P0.06,
    // red P0.26) go off (active low: the LED task cannot run once the executor halts, so a lit LED
    // would stay lit).
    off_pins: &[(0, 6, Level::High), (0, 26, Level::High)],
    hibernate_keep: &[],
    // An SX1262 board.
    // ZephCore's default TX power (no `CONFIG_ZEPHCORE_DEFAULT_TX_POWER_DBM` in `board.conf`).
    default_tx_dbm: None,
    lr2021: None,
    lr1110: None,
};

impl BoardDef for XiaoNrf52840 {
    const SPEC: BoardSpec = SPEC;

    fn take(p: embassy_nrf::Peripherals) -> (BoardParts, ChipParts) {
        // Park first: every LED off (active low), the battery divider enable low (driving it high
        // or leaving it floating puts AIN7 at or above the GPIO maximum), HICHG low.
        let heartbeat = Output::new(p.P0_06, Level::High, OutputDrive::Standard);
        let radio = Output::new(p.P0_26, Level::High, OutputDrive::Standard);
        let mut parked = Vec::new();
        park(&mut parked, p.P0_30.into(), Level::High); // green LED off
        park(&mut parked, p.P0_13.into(), Level::Low); // HICHG: 100 mA charge current
        let vbat_enable = Output::new(p.P0_14, Level::Low, OutputDrive::Standard);

        let lora = LoraPins {
            spi: crate::chip::LoraSpi::Spim2(p.SPI2),
            sck: p.P1_13.into(),
            miso: p.P1_14.into(),
            mosi: p.P1_15.into(),
            nss: p.P0_04.into(),
            reset: p.P0_28.into(),
            busy: p.P0_29.into(),
            dio1: p.P0_03.into(),
            rx_en: Some(p.P0_05.into()),
            tx_en: None,
            lna_bypass: None,
        };
        let battery = BatteryHw {
            spec: SPEC.battery.expect("the XIAO measures its battery"),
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
                .expect("the XIAO has an external flash")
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
            display: None,
            // RAK3401: the RAK12500 GPS (WisBlock slot) would be built here as a `GpsHw`.
            #[cfg(feature = "gps")]
            gps: None,
            // D6 = P1.11 (TX), D7 = P1.12 (RX), the XIAO's UART pins.
            #[cfg(all(feature = "rs232-bridge", feature = "nrf52840"))]
            bridge_uart: Some(crate::chip::bridge_uart::BridgeUartHw {
                uarte: p.UARTE0,
                timer: p.TIMER1,
                ppi_a: p.PPI_CH0,
                ppi_b: p.PPI_CH1,
                ppi_group: p.PPI_GROUP0,
                tx: p.P1_11.into(),
                rx: p.P1_12.into(),
                rx_raw: (1, 12),
            }),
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
