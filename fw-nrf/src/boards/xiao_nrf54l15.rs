//! Seeed XIAO nRF54L15 with the Wio-SX1262.
//!
//! Every value is checked against ZephCore's `boards/nrf54l/xiao_nrf54l15/board.overlay` and the
//! XIAO core-board facts in its devicetree:
//!
//! | function | pin |
//! |---|---|
//! | LoRa SPIM00 (`SERIAL00`) | SCK P2.01, MOSI P2.02, MISO P2.04 |
//! | NSS / NRESET / BUSY / DIO1 | P1.10 / P1.06 / P1.07 / P1.05 (DIO1 pulled down) |
//! | RF switch RXEN | P1.11 (TX side: DIO2) |
//! | antenna switch (2.4 GHz) | RF_SW_PWR P2.03 high, RF_SW_CTL P2.05 low |
//! | battery | AIN7 = P1.14, divider enable VBAT_EN P1.15 held high, `mV = raw * 7200 / 4096` |
//! | LED (active low) | `led0` P2.00 |
//! | user button | P0.00 (wakes from System OFF) |
//! | wired link | UARTE20: TX P1.09, RX P1.08 (the SAMD11 CDC bridge) |
//!
//! Without RF_SW_PWR high and RF_SW_CTL low the BLE side comes up deaf, so `take` parks them
//! before anything else runs. No external flash and no radio LED (`lora-tx-led` is not set).

use em_radio::{LoraChipKind, LoraHwCaps, PaMode, Tcxo};
use embassy_nrf::gpio::{Level, Output, OutputDrive};
use embassy_nrf::saadc::Input;
use embermesh::ext::battery_curve::OCV_GENERIC;
use heapless::Vec;

use crate::board::{
    BatteryHw, BatterySpec, BoardDef, BoardParts, BoardSpec, EnableMode, Leds, LoraPins, WakePin,
    XtalCaps, park, park_raw,
};
use crate::chip::{ChipParts, WiredParts, chip_parts};

/// The XIAO nRF54L15 board.
#[derive(Debug)]
pub struct XiaoNrf54l15;

/// The XIAO nRF54L15's description.
pub static SPEC: BoardSpec = BoardSpec {
    name: "xiao_nrf54l15",
    // CONFIG_ZEPHCORE_BOARD_NAME, which ZephyrBoard::getManufacturerName returns.
    manufacturer: "XIAO nRF54L15",
    lora: LoraHwCaps {
        chip: LoraChipKind::Sx1262,
        // dio3-tcxo-voltage = SX126X_DIO3_TCXO_1V8, tcxo-power-startup-delay-ms = 10.
        tcxo: Some(Tcxo {
            mv: 1800,
            startup_us: 10_000,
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
    // The 2:1 divider on AIN7 (P1.14), enabled by VBAT_EN (P1.15, a boot-on regulator upstream).
    // Gain 1/4 on the 0.9 V reference gives a 3.6 V full scale: the multiplier is 3.6 V * 2.
    battery: Some(BatterySpec {
        mult: 7200,
        enable: Some(EnableMode::AlwaysOnHigh),
    }),
    ext_flash: None,
    radio_led: false,
    hb_led: true,
    // No board battery curve: ZephCore's default, `battery_curve_default.ocv_mv[0]`.
    battery_full_mv: OCV_GENERIC[0],
    // sw0, P0.00, pull-up, active low.
    wake_button: Some(WakePin {
        port: 0,
        pin: 0,
        active_high: false,
    }),
    display: None,
    // Ignored on the nRF54L: embassy-nrf always enables the DC-DC and the chip falls back to the
    // LDO if it finds no inductor.
    nrf_dcdc_reg1: true,
    // `&lfclk { k32src = "xtal"; k32src-accuracy-ppm = <20>; }`: the XIAO's own 32.768 kHz crystal.
    lfxo_ppm: 20,
    // Upstream `xiao_nrf54l15` DTS: `&lfxo` and `&hfxo` `load-capacitors = "internal"`,
    // `load-capacitance-femtofarad = <16000>`; ZephCore overrides neither (checked on hardware).
    xtal: Some(XtalCaps {
        hfxo_ff: Some(16_000),
        lfxo_ff: Some(16_000),
    }),
    // NRESET P1.06.
    lora_nreset: (1, 6),
    // Pins keep their level in System OFF, and only the wake button (P0.00) is needed there.
    // ZephCore leaves all of these as they ran; EmberMesh drives them, and boot drives each back:
    // - LED P2.00 high: the LED is active low, a low pin would stay lit.
    // - RF_SW_PWR P2.03 low: the 2.4 GHz antenna switch is unused while the chip is off.
    //   RF_SW_CTL P2.05 stays low, so no pin drives the unpowered switch.
    // - VBAT_EN P1.15 low: opens the battery divider, which would drain the cell through its
    //   resistors; only the battery sampler needs it.
    // - RXEN P1.11 low: the LoRa RF switch input; the radio is held in reset.
    // - P0.01 low: the PDM/IMU rail enable, which nothing on this board uses.
    off_pins: &[
        (2, 0, Level::High),
        (2, 3, Level::Low),
        (1, 15, Level::Low),
        (1, 11, Level::Low),
        (0, 1, Level::Low),
    ],
    // An SX1262 board.
    // ZephCore's default TX power (no `CONFIG_ZEPHCORE_DEFAULT_TX_POWER_DBM` in `board.conf`).
    default_tx_dbm: None,
    lr2021: None,
    lr1110: None,
};

impl BoardDef for XiaoNrf54l15 {
    const SPEC: BoardSpec = SPEC;

    fn take(p: embassy_nrf::Peripherals) -> (BoardParts, ChipParts) {
        let mut parked = Vec::new();
        // The 2.4 GHz antenna switch: power high, control low. Without both, BLE is deaf.
        park(&mut parked, p.P2_03.into(), Level::High); // RF_SW_PWR
        park(&mut parked, p.P2_05.into(), Level::Low); // RF_SW_CTL
        // RXEN low until the radio service takes the pin over (it stays a plain output).
        park_raw(1, 11, Level::Low);
        // VBAT_EN high: the divider is on for the whole run (the battery sampler keeps the pin).
        let vbat_enable = Output::new(p.P1_15, Level::High, OutputDrive::Standard);
        // led0 P2.00 is active low: off is high.
        let heartbeat = Output::new(p.P2_00, Level::High, OutputDrive::Standard);

        let lora = LoraPins {
            spi: crate::chip::LoraSpi::Spim00(p.SERIAL00),
            sck: p.P2_01.into(),
            miso: p.P2_04.into(),
            mosi: p.P2_02.into(),
            nss: p.P1_10.into(),
            reset: p.P1_06.into(),
            busy: p.P1_07.into(),
            dio1: p.P1_05.into(),
            rx_en: Some(p.P1_11.into()),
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
