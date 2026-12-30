//! Heltec Mesh Node T096 (nRF52840, SX1262 behind a KCT8103L PA/LNA, UC6580 GNSS, ST7735S TFT,
//! no external flash).
//!
//! Every value is taken from ZephCore's `boards/nrf52840/heltec_t096`
//! (`heltec_t096_nrf52840.dts`, `-pinctrl.dtsi`, `board.conf`, `README.md`, which checks the pins
//! against Heltec's Mesh_Node_T096_V0.2 schematic) and upstream MeshCore's `variants/heltec_t096`
//! (`platformio.ini`, `LoRaFEMControl.cpp`):
//!
//! | function | pin |
//! |---|---|
//! | LoRa SPIM2 | SCK P1.08, MOSI P0.11, MISO P0.14 |
//! | NSS / NRESET / BUSY / DIO1 | P0.05 / P0.16 / P0.19 / P0.21 (DIO1 pulled down) |
//! | FEM TX/RX path (KCT8103L CPS) | SX1262 DIO2 (no MCU line) |
//! | FEM chip enable (CSD) | P0.12, held high while the node runs |
//! | FEM receive path (CTX) | P1.09: high while transmitting; otherwise low (RX through the LNA), or high with `radio.fem.rxgain off` (LNA bypassed) |
//! | FEM rail (VFEM_Ctrl) | P0.30, active high, held on while the node runs |
//! | battery | AIN1 = P0.03, divider enable P1.15 (high during a read), `mV = raw * 17728 / 4096` |
//! | LED (active high) | white P0.28 = `led0` = `lora-tx-led` |
//! | peripheral rail (Vext_Ctrl: TFT; MeshCore says GNSS too) | P0.26, active high, held on while the node runs |
//! | GNSS UC6580 (feature `gps`) | UART0 RX P0.23 (TX P0.25 unused), 115200, rail P0.06 active low, reset P1.14 active low |
//! | TFT ST7735S 160x80 (feature `display`) | SPIM3: SCK P0.20, MOSI P0.17 (write only); CS P0.22, D/C P0.15, RES P0.13 |
//! | TFT backlight (LEDA) | P1.12, active low |
//! | user button (the only one; wakes from System OFF) | P1.10 |
//!
//! # FEM and TX power (safety)
//!
//! The SX1262 drives a KCT8103L PA, whose gain is added to the chip's setting: Heltec rates the
//! board's maximum LoRa output at 28 +/- 1 dBm. Upstream MeshCore sets `LORA_TX_POWER=9` ("9 dBm +
//! ~13 dB KCT8103L gain = ~22 dBm output") and `MAX_LORA_TX_POWER=22` ("max SX1262 output -> ~28
//! dBm at antenna"); ZephCore's `board.conf` sets `CONFIG_ZEPHCORE_DEFAULT_TX_POWER_DBM=9` and leaves
//! `CONFIG_ZEPHCORE_MAX_TX_POWER_DBM` at its Kconfig default, 22, which `NodePrefs.h` and
//! `LoRaRadio.cpp` clamp every setting to. EmberMesh does the same: a fresh node starts at
//! [`DEFAULT_TX_DBM`] (9 dBm), and [`MAX_TX_DBM`] (22 dBm, the board's rated maximum output) caps
//! `set tx`, the companion's set-tx-power and the driver.
//!
//! The FEM lines follow MeshCore's `LoRaFEMControl` for the T096: VFEM on, 1 ms, then CSD high;
//! CTX high in TX, and outside TX low with the LNA on (the default) or high with it bypassed.
//! `radio.fem.rxgain` drives CTX through the radio driver's `lna_bypass` line as ZephCore drives
//! its `lna-bypass-gpios`, `tx || fem_rx_off`; CSD is never the knob. ZephCore drops CSD in the
//! radio's sleep; here it stays high while the node runs (the radio only sleeps on the way to
//! System OFF, where `off_pins` drops it).
//!
//! # Display
//!
//! The panel is the T1's class (ST7735S, 160x80, same init, same window offsets) mounted the
//! other way round: ZephCore's MADCTL is 0xA8 (MY | MV | BGR) against the T1's 0x68. The UI is
//! the T1's, without the buzzer, and with one button: two taps are the previous page (ZephCore's
//! T096 ladder, `pure::taps::tap_action`).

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
    BatteryHw, BatterySpec, BoardDef, BoardParts, BoardSpec, DisplaySpec, EnableMode, Leds,
    LoraPins, WakePin, park, set_leds_active_high,
};
#[cfg(feature = "display")]
use crate::board::{DisplayButtons, DisplayHw};
#[cfg(feature = "gps")]
use crate::chip::gps::GpsHw;
use crate::chip::st7735::Panel;
use crate::chip::{ChipParts, WiredParts, chip_parts};

/// The Heltec Mesh Node T096 board.
#[derive(Debug)]
pub struct HeltecT096;

/// The highest SX1262 setting, dBm: ZephCore's cap (`CONFIG_ZEPHCORE_MAX_TX_POWER_DBM`, 22 by
/// default) and upstream MeshCore's `MAX_LORA_TX_POWER`, about 28 dBm out of the FEM.
pub const MAX_TX_DBM: i8 = 22;

/// The SX1262 setting a fresh node starts with, dBm: ZephCore's
/// `CONFIG_ZEPHCORE_DEFAULT_TX_POWER_DBM` and MeshCore's `LORA_TX_POWER` (about 22 dBm out).
pub const DEFAULT_TX_DBM: i8 = 9;

/// The T096's description.
pub static SPEC: BoardSpec = BoardSpec {
    name: "heltec_t096",
    // CONFIG_ZEPHCORE_BOARD_NAME.
    manufacturer: "Heltec T096",
    lora: LoraHwCaps {
        // A plain SX1262: it gets every SX1262 setting of the driver.
        chip: LoraChipKind::Sx1262,
        // dio3-tcxo-voltage = SX126X_DIO3_TCXO_1V8, tcxo-power-startup-delay-ms = 5.
        tcxo: Some(Tcxo {
            mv: 1800,
            startup_us: 5000,
        }),
        // dio2-tx-enable: DIO2 drives the KCT8103L CPS.
        dio2_rf_switch: true,
        // The FEM's CTX on P1.09 (`LoraPins::lna_bypass`).
        rx_tx_enable_pins: true,
        max_power_dbm: MAX_TX_DBM,
        // No `regulator-ldo` property: Zephyr's sx126x driver uses the DC-DC.
        regulator_dcdc: true,
        pa_mode: PaMode::Table,
    },
    // AIN1 = P0.03, R22 390K / R23 100K, vbat-mv-multiplier = 17728; ADC_Ctrl P1.15 active high.
    battery: Some(BatterySpec {
        mult: 17728,
        // ZephCore: regulator_enable, k_msleep(10), read, regulator_disable (as on the T1).
        enable: Some(EnableMode::PerReadHigh { settle_us: 10_000 }),
    }),
    // The schematic has a flash footprint, but ZephCore leaves QSPI disabled: the part is not
    // identified.
    ext_flash: None,
    // lora-tx-led and led0 are the same white LED.
    radio_led: true,
    hb_led: true,
    // No board battery curve: ZephCore's default, `battery_curve_default.ocv_mv[0]`.
    battery_full_mv: OCV_GENERIC[0],
    // sw0 = user_button, P1.10 (pull-up, active low), as ZephCore. The only button. On the T1
    // the Adafruit bootloader reads P1.10 held at reset as a DFU request; if the T096's does too,
    // waking with it lands in BLE OTA (see docs/flashing.md).
    wake_button: Some(WakePin {
        port: 1,
        pin: 10,
        active_high: false,
    }),
    // ZephCore's T096 devicetree: ST7735S 160x80, MADCTL 0xA8 (MY | MV | BGR), no inversion,
    // caset 0..159 and raset 24..103 (offsets 0 and 24, as the T1).
    display: Some(DisplaySpec {
        panel: Panel {
            x_offset: 0,
            y_offset: 24,
            madctl: 0xA8,
            invert: false,
        },
        // Vext_Ctrl (P0.26) is not the display task's: it may feed more than the panel, and
        // ZephCore never switches it at run time, so `take` holds it on (`DisplayHw::power` is
        // `None`). These two are unused.
        power_active_low: false,
        power_settle_ms: 10,
        // LEDA P1.12: PIN_TFT_LEDA_CTL_ACTIVE=LOW.
        backlight_active_low: true,
        backlight_timeout_s: 10,
        quarter_turn: false,
        prev_wakes_only: false,
        // CONFIG_ZEPHCORE_UI_BUZZER=n: no buzzer.
        buzzer: None,
        // One button: two taps page back (ZephCore's T096 multi-tap ladder).
        single_button: true,
        manual_light: false,
    }),
    // `&reg1 { regulator-initial-mode = <NRF5X_REG_MODE_DCDC>; }` (heltec_t096_nrf52840.dts).
    nrf_dcdc_reg1: true,
    xtal: None,
    // NRESET P0.16 (`reset-gpios`).
    lora_nreset: (0, 16),
    // ZephCore's power-off leaves the boot-on rails (`vfem_enable` P0.30, `tft_pwr_enable`
    // P0.26) on, and the radio's sleep drops the FEM's CSD (P0.12). EmberMesh drops all three
    // for System OFF (the FEM and the panel draw nothing useful there) and holds the backlight
    // (P1.12, active low) off. CTX (P1.09) goes low too: the radio's sleep lowers it, but a radio
    // stopped mid-transmit must not leave it high into an unpowered FEM. The GNSS rail has its
    // own path (`gps::shutdown`). The white LED (P0.28, active high) goes off as well: the LED task
    // cannot run once the executor halts, so a lit LED would stay lit.
    off_pins: &[
        (0, 28, Level::Low),
        (1, 9, Level::Low),
        (0, 12, Level::Low),
        (0, 30, Level::Low),
        (0, 26, Level::Low),
        (1, 12, Level::High),
    ],
    hibernate_keep: &[],
    // CONFIG_ZEPHCORE_DEFAULT_TX_POWER_DBM=9: the FEM adds its gain to the chip's setting.
    default_tx_dbm: Some(DEFAULT_TX_DBM),
    // An SX1262 board.
    lr2021: None,
    lr1110: None,
};

// A cap above ZephCore's would overdrive the FEM, and a default above 9 dBm would start a fresh
// node louder than ZephCore and MeshCore do: fail the build, not the hardware.
const _: () = assert!(SPEC.lora.max_power_dbm == 22);
const _: () = assert!(matches!(SPEC.default_tx_dbm, Some(9)));

impl BoardDef for HeltecT096 {
    const SPEC: BoardSpec = SPEC;

    fn take(p: embassy_nrf::Peripherals) -> (BoardParts, ChipParts) {
        set_leds_active_high();
        // P0.28 -> R25 -> LED -> GND: off at low.
        let white = Output::new(p.P0_28, Level::Low, OutputDrive::Standard);

        // The FEM's CTX (PA_CTX, P1.09) low before its rail and enable come up, and driven from
        // here on: the radio driver takes this output (`lna_bypass`) and raises it to transmit
        // or to bypass the LNA; the images that never build the radio (maint, wipe, the fault
        // console) keep it low.
        let ctx = Output::new(p.P1_09, Level::Low, OutputDrive::Standard);

        let mut parked = Vec::new();
        // The FEM: its rail first, 1 ms (the regulator's startup-delay-us), then its chip enable,
        // as MeshCore's `LoRaFEMControl::init`. The radio's reset comes later and adds more
        // settling.
        park(&mut parked, p.P0_30.into(), Level::High);
        // 1 ms at 64 MHz.
        cortex_m::asm::delay(64_000);
        park(&mut parked, p.P0_12.into(), Level::High);
        // The peripheral rail (Vext_Ctrl, active high): boot-on and never switched in ZephCore.
        park(&mut parked, p.P0_26.into(), Level::High);

        // The GNSS rail (VGNSS_CTRL, P0.06, active low) is off; with the `gps` feature the GPS task
        // owns it and the UC6580's reset (GNSS_RST, P1.14, active low, held asserted while off).
        #[cfg(not(feature = "gps"))]
        park(&mut parked, p.P0_06.into(), Level::High);
        #[cfg(feature = "gps")]
        let gps = Some(GpsHw {
            uarte: p.UARTE0,
            timer: p.TIMER1,
            ppi_a: p.PPI_CH0,
            ppi_b: p.PPI_CH1,
            ppi_group: p.PPI_GROUP0,
            // GNSS_TX -> nRF P0.23. The MCU's own TX, P0.25, is left undriven: the module takes
            // no commands, and a high level into an unpowered module would back-feed it.
            rx: p.P0_23.into(),
            rail: Output::new(p.P0_06, Level::High, OutputDrive::Standard),
            rail_active_low: true,
            rail_raw: (0, 6),
            reset: Some(Output::new(p.P1_14, Level::Low, OutputDrive::Standard)),
            reset_active_low: true,
            reset_raw: Some((1, 14)),
            wake_pulse: None,
            // No backup supply or standby pin is wired: every standby is a full power-off.
            caps: GpsCaps {
                standby_keeps_state: false,
            },
            baud: embassy_nrf::uarte::Baudrate::Baud115200,
        });
        // With the `display` feature the backlight (held off here) belongs to the display task,
        // which also gets the SPIM3 bus, the panel's control lines and the button.
        #[cfg(feature = "display")]
        let display = Some(DisplayHw {
            spi: p.SPI3,
            sck: p.P0_20.into(),
            mosi: p.P0_17.into(),
            cs: Output::new(p.P0_22, Level::High, OutputDrive::Standard),
            dc: Output::new(p.P0_15, Level::Low, OutputDrive::Standard),
            rst: Output::new(p.P0_13, Level::High, OutputDrive::Standard),
            // Vext is parked on above.
            power: None,
            busy: None,
            backlight: Some(Output::new(p.P1_12, Level::High, OutputDrive::Standard)),
            // sw0 = user_button (P1.10); there is no second button.
            buttons: Some(DisplayButtons {
                next: GpioInput::new(p.P1_10, Pull::Up),
                prev: None,
            }),
        });
        #[cfg(not(feature = "display"))]
        park(&mut parked, p.P1_12.into(), Level::High); // backlight off
        // ADC divider off until a read.
        let adc_enable = Output::new(p.P1_15, Level::Low, OutputDrive::Standard);

        let lora = LoraPins {
            spi: crate::chip::LoraSpi::Spim2(p.SPI2),
            sck: p.P1_08.into(),
            miso: p.P0_14.into(),
            mosi: p.P0_11.into(),
            nss: p.P0_05.into(),
            reset: p.P0_16.into(),
            busy: p.P0_19.into(),
            dio1: p.P0_21.into(),
            rx_en: None,
            tx_en: None,
            // PA_CTX: high in TX (MeshCore `setTxModeEnable`); in RX low with the LNA on, high
            // with it bypassed (`setRxModeEnable`).
            lna_bypass: Some(ctx),
        };
        let battery = BatteryHw {
            spec: SPEC.battery.expect("the T096 measures its battery"),
            ain: p.P0_03.degrade_saadc(),
            enable: Some(adc_enable),
        };
        let board = BoardParts {
            spec: &SPEC,
            lora,
            leds: Leds {
                heartbeat: Some(white),
                radio: None,
                shared: true,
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
            // The I2C header (P0.07 SDA, P0.08 SCL) is not wired here yet. ZephCore enables it
            // (`i2c0` with `common/sensors-i2c.dtsi`) and probes its usual environment sensors.
            #[cfg(all(feature = "env-sensors", feature = "nrf52840"))]
            env_i2c: None,
        };
        // QSPI stays unclaimed: no flash is identified on this board.
        (board, chip_parts!(p, None, WiredParts { usbd: p.USBD }))
    }
}
