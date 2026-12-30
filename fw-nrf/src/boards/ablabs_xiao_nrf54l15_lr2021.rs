//! AB Labs XIAO LR2021 carrier: a Seeed XIAO nRF54L15 on a carrier with the Wio-LR2021.
//!
//! Every value is checked against ZephCore's `boards/nrf54l/ab_labs_xiao_nrf54l15_lr2021` (DTS,
//! pin control and `board.conf`). The XIAO-internal parts (battery divider, LED, button, crystals,
//! 2.4 GHz antenna switch, UARTE20) are those of [`super::xiao_nrf54l15`].
//!
//! | function | pin |
//! |---|---|
//! | LoRa SPIM22 (`SERIAL22`) | SCK P1.07 (D3), MOSI P1.10 (D4), MISO P1.11 (D5) |
//! | NSS / BUSY / NRESET | P1.06 (D2) / P1.05 (D1) / P2.08 (D6) |
//! | IRQ (LR2021 DIO8) | P1.04 (D0), pulled down, through a wire from D8 |
//! | antenna switch (2.4 GHz) | RF_SW_PWR P2.03 high, RF_SW_CTL P2.05 low |
//! | battery | AIN7 = P1.14, divider enable VBAT_EN P1.15 held high, `mV = raw * 7200 / 4096` |
//! | LED (active low) | `led0` P2.00 |
//! | user button | P0.00 (wakes from System OFF) |
//! | wired link | UARTE20: TX P1.09, RX P1.08 (the SAMD11 CDC bridge) |
//!
//! The radio drives its IRQ on DIO8, which the carrier routes to D8 = P2.01. Port P2 has no
//! GPIOTE, so a wire carries the signal from D8 to D0 (P1.04). P2.01 is never configured: it stays
//! high-Z so it does not fight the wire. The LR2021's DIO7 (D7, P2.07) and DIO11 (D9, P2.04) are
//! unused and also left alone. The bus is SPIM22 because the radio is on D3..D5 (port P1), not on
//! the XIAO's SPIM00 pins.
//!
//! Two values deviate from ZephCore's DTS for this board, both taken from the XIAO nRF54L15 core
//! board as EmberMesh checked it on hardware; the HIL of this carrier confirms them:
//! - the LED: the DTS declares `led0` active high; it is driven active low here, as on the xiao54.
//! - the battery: the DTS has no battery ADC; the XIAO's own divider on AIN7 is read here, as on
//!   the xiao54.
//!
//! The Wio-LR2021 has a 32 MHz TCXO on VTCXO at 1.6 V and no RF-switch DIOs. TX power is capped at
//! 17 dBm: the carrier raises PA_OVP/OCP at 18 and 20..22 dBm.

use em_radio::lr2021::{Lr2021Config, RfSwitchConfig};
use em_radio::{LoraChipKind, LoraHwCaps, PaMode, Tcxo};
use embassy_nrf::gpio::{Level, Output, OutputDrive};
use embassy_nrf::saadc::Input;
use embermesh::ext::battery_curve::OCV_GENERIC;
use heapless::Vec;

use crate::board::{
    BatteryHw, BatterySpec, BoardDef, BoardParts, BoardSpec, EnableMode, Leds, LoraPins, WakePin,
    XtalCaps, park,
};
use crate::chip::{ChipParts, LoraSpi, WiredParts, chip_parts};

/// The AB Labs XIAO LR2021 carrier.
#[derive(Debug)]
pub struct AblabsXiaoNrf54l15Lr2021;

/// The highest TX power the carrier takes cleanly (ZephCore `CONFIG_ZEPHCORE_MAX_TX_POWER_DBM`).
const MAX_TX_DBM: i8 = 17;

/// The carrier's description.
pub static SPEC: BoardSpec = BoardSpec {
    name: "ablabs_xiao_nrf54l15_lr2021",
    // CONFIG_ZEPHCORE_BOARD_NAME, which ZephyrBoard::getManufacturerName returns.
    manufacturer: "AB Labs LLC Xiao-nrf54 LR2021",
    lora: LoraHwCaps {
        chip: LoraChipKind::Lr2021,
        // tcxo-voltage = <1600>; the startup delay is the lr20xx driver's default (5 ms).
        tcxo: Some(Tcxo {
            mv: 1600,
            startup_us: 5_000,
        }),
        // The LR2021 has no DIO2 switch control and the module no RF-switch lines.
        dio2_rf_switch: false,
        rx_tx_enable_pins: false,
        max_power_dbm: MAX_TX_DBM,
        // Ignored by the LR2021 driver (it runs the chip on its LDO, as ZephCore).
        regulator_dcdc: true,
        pa_mode: PaMode::Table,
    },
    // As the XIAO nRF54L15: the 2:1 divider on AIN7 (P1.14), enabled by VBAT_EN (P1.15).
    battery: Some(BatterySpec {
        mult: 7200,
        enable: Some(EnableMode::AlwaysOnHigh),
    }),
    ext_flash: None,
    radio_led: false,
    hb_led: true,
    battery_full_mv: OCV_GENERIC[0],
    // sw0, P0.00, pull-up, active low.
    wake_button: Some(WakePin {
        port: 0,
        pin: 0,
        active_high: false,
    }),
    display: None,
    // Ignored on the nRF54L (embassy-nrf always enables the DC-DC); the DTS sets DCDC mode.
    nrf_dcdc_reg1: true,
    // `&lfxo` and `&hfxo`: `load-capacitors = "internal"`, `load-capacitance-femtofarad = <16000>`.
    xtal: Some(XtalCaps {
        hfxo_ff: Some(16_000),
        lfxo_ff: Some(16_000),
    }),
    // NRESET P2.08 (D6).
    lora_nreset: (2, 8),
    // As xiao_nrf54l15, without its RXEN P1.11 (MISO here; the bus is idle in System OFF):
    // - LED P2.00 high: active low, a low pin would stay lit.
    // - RF_SW_PWR P2.03 low: the 2.4 GHz antenna switch is unused while the chip is off.
    // - VBAT_EN P1.15 low: opens the battery divider, which would drain the cell.
    // - P0.01 low: the PDM/IMU rail enable, which nothing on this board uses.
    off_pins: &[
        (2, 0, Level::High),
        (2, 3, Level::Low),
        (1, 15, Level::Low),
        (0, 1, Level::Low),
    ],
    // VBAT_EN P1.15 feeds the battery divider, which the hibernation reads.
    hibernate_keep: &[(1, 15)],
    // ZephCore's default TX power, under the carrier's 17 dBm cap (no
    // `CONFIG_ZEPHCORE_DEFAULT_TX_POWER_DBM` in `board.conf`).
    default_tx_dbm: None,
    // irq-dio = <8>, rx-boosted, no rfswitch-* properties.
    lr2021: Some(Lr2021Config {
        irq_dio: 8,
        rf_switch: RfSwitchConfig {
            enable: 0,
            standby: 0,
            rx_lf: 0,
            rx_hf: 0,
            tx_lf: 0,
            tx_hf: 0,
        },
        rx_boosted: true,
    }),
    lr1110: None,
};

// The power cap is the carrier's PA limit: do not raise it without a supply analysis.
const _: () = assert!(SPEC.lora.max_power_dbm == 17);

impl BoardDef for AblabsXiaoNrf54l15Lr2021 {
    const SPEC: BoardSpec = SPEC;

    fn take(p: embassy_nrf::Peripherals) -> (BoardParts, ChipParts) {
        let mut parked = Vec::new();
        // The 2.4 GHz antenna switch: power high, control low. Without both, BLE is deaf.
        park(&mut parked, p.P2_03.into(), Level::High); // RF_SW_PWR
        park(&mut parked, p.P2_05.into(), Level::Low); // RF_SW_CTL
        // VBAT_EN high: the divider is on for the whole run (the battery sampler keeps the pin).
        let vbat_enable = Output::new(p.P1_15, Level::High, OutputDrive::Standard);
        // led0 P2.00 is active low: off is high.
        let heartbeat = Output::new(p.P2_00, Level::High, OutputDrive::Standard);

        // P2.01 (D8, the LR2021's DIO8) is deliberately not taken: it stays high-Z.
        let lora = LoraPins {
            spi: LoraSpi::Spim22(p.SERIAL22),
            sck: p.P1_07.into(),
            miso: p.P1_11.into(),
            mosi: p.P1_10.into(),
            nss: p.P1_06.into(),
            reset: p.P2_08.into(),
            busy: p.P1_05.into(),
            dio1: p.P1_04.into(),
            rx_en: None,
            tx_en: None,
            lna_bypass: None,
        };
        let battery = BatteryHw {
            spec: SPEC.battery.expect("the XIAO measures its battery"),
            ain: p.P1_14.degrade_saadc(),
            enable: Some(vbat_enable),
        };
        let board = BoardParts {
            spec: &SPEC,
            lora,
            leds: Leds {
                heartbeat: Some(heartbeat),
                radio: None,
                shared: false,
            },
            battery: Some(battery),
            parked,
        };
        (
            board,
            chip_parts!(
                p,
                None,
                WiredParts {
                    uarte: p.SERIAL20,
                    rx: p.P1_08.into(),
                    tx: p.P1_09.into(),
                }
            ),
        )
    }
}
