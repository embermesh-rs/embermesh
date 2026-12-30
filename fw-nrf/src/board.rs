//! Board descriptions, the board-owned hardware, the [`NrfBoard`] facts for the roles and the LED
//! task.
//!
//! A board module (`boards/*`) describes one board: a [`BoardSpec`] of capability values and a
//! [`BoardDef::take`] that parks every rail and LED first and returns the pins it assigns in
//! [`BoardParts`]. Shared code branches only on the spec.

use core::cell::Cell;
use core::sync::atomic::{AtomicBool, AtomicU16, AtomicU32, Ordering};

use em_app::{TX_LED, TX_LED_CHANGED, TestedRng};
use em_radio::LoraHwCaps;
use embassy_futures::select::select4;
use embassy_nrf::Peri;
#[cfg(feature = "display")]
use embassy_nrf::gpio::Input;
use embassy_nrf::gpio::{AnyPin, Level, Output};
use embassy_nrf::saadc::AnyInput;
use embassy_sync::blocking_mutex::Mutex;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::signal::Signal;
use embassy_time::{Duration, Instant, Timer};
use embermesh::board::Board;
use embermesh::bootloader::GdfuBootloader;
use embermesh::cli::{OtaStart, OtaStop};
use embermesh::storage::StorageUsage;
use heapless::{String, Vec};
use meshcore::rng::Rng;

use crate::chip::ChipParts;
use crate::chip::rng::NrfEntropy;
use crate::chip::st7735::Panel;
use crate::chip::temp;
use crate::pure::blink::{
    HEARTBEAT_ON_MS, HEARTBEAT_PERIOD_MS, find_lit, find_next_change_ms, flash_end, flash_left_ms,
    heartbeat_lit,
};
use crate::pure::reset::REASON_LEN;

/// A GPIO that wakes the chip from System OFF: by default pulled up, waking when low.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WakePin {
    /// GPIO port: 0 or 1 on the nRF52840 (0 to 2 on the nRF54L15).
    pub port: u8,
    /// Pin within the port.
    pub pin: u8,
    /// `false`: pulled up, active (pressed) and waking when low. `true`: no pull (the board has
    /// its own), active and waking when high.
    pub active_high: bool,
}

/// Crystal load capacitances to program at boot (nRF54L only: the nRF52 boards have `None`).
/// Femtofarads; `None` leaves the chip's reset value.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct XtalCaps {
    /// HFXO (32 MHz) load capacitance.
    pub hfxo_ff: Option<u32>,
    /// LFXO (32.768 kHz) load capacitance.
    pub lfxo_ff: Option<u32>,
}

/// How the battery divider is switched.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EnableMode {
    /// The enable pin is held low always (XIAO P0.14: driving it high lifts AIN7 to the GPIO
    /// absolute maximum).
    AlwaysOnLow,
    /// The enable pin goes high for each read (T1 P0.11).
    PerReadHigh {
        /// Settling time after raising the pin, microseconds.
        settle_us: u32,
    },
    /// The enable pin is held high always (XIAO nRF54L15 VBAT_EN P1.15, a boot-on regulator in
    /// ZephCore's devicetree). Only on the nRF54L15: a variant on the nRF52 would grow
    /// the derived impls of those images.
    #[cfg(feature = "nrf54l15")]
    AlwaysOnHigh,
}

/// Battery measurement: `mV = raw * mult / 4096` (gain 1/6, internal reference, 12 bit, 10 us).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BatterySpec {
    /// Divider multiplier.
    pub mult: u32,
    /// How the divider is enabled, if switched.
    pub enable: Option<EnableMode>,
}

/// An external QSPI flash chip.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExtFlashSpec {
    /// The JEDEC ids the board's part may answer with (a board revision can fit another maker's
    /// part), checked before any write.
    pub jedec_id: &'static [[u8; 3]],
    /// Chip size in bytes.
    pub size: u32,
    /// Start of the littlefs partition.
    pub part_offset: u32,
    /// Length of the littlefs partition.
    pub part_len: u32,
    /// Wait after releasing deep power-down, microseconds.
    pub dpd_exit_us: u32,
}

/// A board's TFT: the panel and how its rails are switched.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DisplaySpec {
    /// The glass: window offsets, MADCTL, inversion, colours.
    pub panel: Panel,
    /// The panel supply switch is active low (a P-FET on the rail).
    pub power_active_low: bool,
    /// The backlight switch is active low.
    pub backlight_active_low: bool,
    /// Time the supply needs to settle before the reset, milliseconds.
    pub power_settle_ms: u32,
    /// The backlight goes off this long after the splash, seconds.
    pub backlight_timeout_s: u32,
    /// The e-paper glass is a quarter turn clockwise from the UI buffer (the T-Echo; feature
    /// `epd`): the panel is sent the buffer's columns as rows.
    pub quarter_turn: bool,
    /// The second button only wakes the screen (the T-Echo's touch pad, which ZephCore maps to
    /// "brightness up": the front light, no page action); otherwise it is the previous page.
    pub prev_wakes_only: bool,
    /// The buzzer's pin on port 0 (the T1's P0.09, the ThinkNode M1's P0.06), if the board has
    /// one: without one the Buzzer page, the three-tap shortcut and the melodies are left out, and
    /// no pin is ever toggled.
    pub buzzer: Option<u8>,
    /// The board has one button (the T096): two taps are the previous page and the LED toggle
    /// moves to three taps, as ZephCore's T096 (`pure::taps::tap_action`).
    pub single_button: bool,
    /// The front light is manual (a bistable panel): only the second button (the touch pad)
    /// lights it, a message does so only if the user enabled "light on message" (a long press of
    /// the second button toggles that), and boot does not. Otherwise the light follows every
    /// wake of the UI.
    /// A board with no light at all ([`DisplayHw::backlight`] is `None`) sets this too: every
    /// button then only keeps the screen awake for the same time.
    pub manual_light: bool,
}

/// What a board is: names and capability values. Shared code branches on these only.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BoardSpec {
    /// Board identifier (the binary name prefix).
    pub name: &'static str,
    /// Manufacturer string (`ver`, CLI): ZephCore's `CONFIG_ZEPHCORE_BOARD_NAME`, which its
    /// `getManufacturerName` returns.
    pub manufacturer: &'static str,
    /// The LoRa front end.
    pub lora: LoraHwCaps,
    /// Battery measurement, if the board has it.
    pub battery: Option<BatterySpec>,
    /// External flash, if the board has it.
    pub ext_flash: Option<ExtFlashSpec>,
    /// A LED shows radio activity (`lora-tx-led`).
    pub radio_led: bool,
    /// A LED shows the heartbeat (`led0`).
    pub hb_led: bool,
    /// Battery voltage that counts as full, millivolts.
    pub battery_full_mv: u16,
    /// The user button that wakes the chip from System OFF (pulled up, low when pressed).
    pub wake_button: Option<WakePin>,
    /// A TFT, if the board has one (its driver is in the `display` feature).
    pub display: Option<DisplaySpec>,
    /// The SoC's REG1 runs as a DC-DC converter (`DCDCEN`): the board has the inductor and
    /// capacitor on DCC. True on every board ZephCore ships (`&reg1 { regulator-initial-mode =
    /// <NRF5X_REG_MODE_DCDC>; }`); set it for a new board only from its schematic or devicetree,
    /// because the chip browns out at boot without the inductor.
    pub nrf_dcdc_reg1: bool,
    /// Crystal load capacitance to program (nRF54L only; `None` on the nRF52 boards).
    pub xtal: Option<XtalCaps>,
    /// The LoRa chip's NRESET as `(port, pin)`, driven low directly before System OFF (ZephCore
    /// `zephcore_power_off` step 3), whether or not the radio's sleep got to hold it.
    pub lora_nreset: (u8, u8),
    /// Pins driven to a fixed level just before System OFF, as `(port, pin, level)`: the rails
    /// ZephCore's `zephcore_power_off` turns off that this firmware keeps on while it runs, and
    /// every LED the LED task drives, at its off level (GPIO levels persist in System OFF, so a
    /// rail left on keeps drawing and a lit LED stays lit). The GPS rail has its own
    /// path ([`crate::chip::gps::shutdown`]) and the LoRa NRESET is held by the radio's sleep.
    pub off_pins: &'static [(u8, u8, Level)],
    /// The pins of [`off_pins`](Self::off_pins), as `(port, pin)`, that keep their level while the
    /// node hibernates on a low battery: what the battery reading or the chip itself needs.
    /// In System OFF, which reads nothing, they go off too.
    pub hibernate_keep: &'static [(u8, u8)],
    /// The TX power a fresh node starts with, dBm, when the board sets one (ZephCore's
    /// `CONFIG_ZEPHCORE_DEFAULT_TX_POWER_DBM` in its `board.conf`); `None` is the SX1262's
    /// 22 dBm. Either way never above `lora.max_power_dbm`.
    pub default_tx_dbm: Option<i8>,
    /// The LR2021 wiring beyond [`LoraHwCaps`] (the chip DIO that is the IRQ, the RF-switch DIOs,
    /// RX boost), on a board whose radio is an LR2021; `None` on an SX126x board. An image built
    /// with feature `lr2021` needs it.
    pub lr2021: Option<em_radio::lr2021::Lr2021Config>,
    /// The LR1110 wiring beyond [`LoraHwCaps`] (the RF-switch DIOs, RX boost, PA setting), on a
    /// board whose radio is an LR1110; `None` elsewhere. An image built with feature `lr1110`
    /// needs it.
    pub lr1110: Option<em_radio::lr1110::Lr1110Config>,
}

/// The LoRa radio's SPI bus and pins, type-erased so the radio task is one concrete type for
/// every board.
pub struct LoraPins {
    /// The SPIM the board wires the radio to (SPIM2 on the nRF52840; SPIM00 or SPIM22 on the
    /// nRF54L15).
    pub spi: crate::chip::LoraSpi,
    /// SPI clock.
    pub sck: Peri<'static, AnyPin>,
    /// SPI MISO.
    pub miso: Peri<'static, AnyPin>,
    /// SPI MOSI.
    pub mosi: Peri<'static, AnyPin>,
    /// Chip select (NSS), driven by the SPI device, not the SPIM.
    pub nss: Peri<'static, AnyPin>,
    /// NRESET.
    pub reset: Peri<'static, AnyPin>,
    /// BUSY.
    pub busy: Peri<'static, AnyPin>,
    /// The radio's IRQ line, pulled down: DIO1 on an SX126x, the DIO named by
    /// [`BoardSpec::lr2021`] (`irq_dio`) on an LR2021, DIO9 on an LR1110.
    pub dio1: Peri<'static, AnyPin>,
    /// RF switch RX enable, if the board has one.
    pub rx_en: Option<Peri<'static, AnyPin>>,
    /// RF switch TX enable (SX126x only), if the board has one: the T-Echo Lite's switch has a
    /// GPIO for each direction. The driver raises it in TX only. Already an output driven low,
    /// from `take`, for the reason [`Self::lna_bypass`] gives.
    pub tx_en: Option<Output<'static>>,
    /// An external FEM's receive-path select (SX126x only; ZephCore's `lna-bypass-gpios`), if the
    /// board has one: the Heltec T096's KCT8103L CTX. The driver holds it high in TX and, while
    /// `radio.fem.rxgain` is off, in every other state; low routes receive through the LNA.
    /// Already an output driven low: the board drives it from `take`, so it never floats, not
    /// before the radio is built and not in the images that never build it (maint, wipe, the
    /// fault console).
    pub lna_bypass: Option<Output<'static>>,
}

/// The page buttons, both pulled up (low when pressed).
#[cfg(feature = "display")]
pub struct DisplayButtons {
    /// Next page (the user button).
    pub next: Input<'static>,
    /// Previous page (the function button; the touch pad on the T-Echo); `None` on a board with
    /// one button (the T096), which pages back with two taps instead.
    pub prev: Option<Input<'static>>,
}

/// The display's SPIM and pins, taken by a board that has a TFT (feature `display`). The control
/// pins are created at their idle level: panel and backlight off, chip select and reset high.
#[cfg(feature = "display")]
pub struct DisplayHw {
    /// The SPIM (SPIM3: SPIM2 is the radio's).
    pub spi: Peri<'static, embassy_nrf::peripherals::SPI3>,
    /// SPI clock.
    pub sck: Peri<'static, AnyPin>,
    /// SPI MOSI (the panel has no data out).
    pub mosi: Peri<'static, AnyPin>,
    /// Chip select.
    pub cs: Output<'static>,
    /// Data/command select.
    pub dc: Output<'static>,
    /// Reset.
    pub rst: Output<'static>,
    /// Panel supply switch, on a board that switches it (the T1; not the T-Echo).
    pub power: Option<Output<'static>>,
    /// The controller's BUSY line (e-paper), high while it works.
    pub busy: Option<Input<'static>>,
    /// Backlight (or front light) switch; `None` on a board with no light (the T-Echo Lite).
    pub backlight: Option<Output<'static>>,
    /// The two page buttons; taken by the sampler task at boot.
    pub buttons: Option<DisplayButtons>,
}

#[cfg(feature = "display")]
impl core::fmt::Debug for DisplayHw {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("DisplayHw").finish_non_exhaustive()
    }
}

/// The LEDs, driven by [`led_task`]. Active low unless the board calls [`set_leds_active_high`]; the
/// outputs are created off.
pub struct Leds {
    /// The heartbeat LED (`led0`).
    pub heartbeat: Option<Output<'static>>,
    /// The radio activity LED (`lora-tx-led`) when it is a different pin from the heartbeat.
    pub radio: Option<Output<'static>>,
    /// The radio activity LED is the heartbeat LED (the T1's one white LED).
    pub shared: bool,
}

/// The battery channel: the SAADC input and the divider enable pin (kept driven for the whole
/// run, since dropping an `Output` releases the pin).
pub struct BatteryHw {
    /// The measurement.
    pub spec: BatterySpec,
    /// The analog input.
    pub ain: AnyInput<'static>,
    /// The divider enable pin, if the board has one.
    pub enable: Option<Output<'static>>,
}

/// Pins parked at a fixed level for the whole run.
pub type Parked = Vec<Output<'static>, 8>;

/// Pins and peripherals the board module claimed.
pub struct BoardParts {
    /// The board's spec.
    pub spec: &'static BoardSpec,
    /// The LoRa SPI bus and pins.
    pub lora: LoraPins,
    /// The LEDs.
    pub leds: Leds,
    /// The battery channel, if the board measures it.
    pub battery: Option<BatteryHw>,
    /// Rails and other pins held at a fixed level (GNSS, sensor and display rails, charger
    /// current select, ...). Only here to stay driven.
    pub parked: Parked,
    /// The TFT's bus and pins, on a board that has one and when the `display` feature is on.
    #[cfg(feature = "display")]
    pub display: Option<DisplayHw>,
    /// The GPS receiver's UART, rail and reset, on a board that has one and when the `gps`
    /// feature is on.
    #[cfg(feature = "gps")]
    pub gps: Option<crate::chip::gps::GpsHw>,
    /// The RS-232 bridge's UART, on a board with free pins for it, when the `rs232-bridge`
    /// feature is on.
    #[cfg(all(feature = "rs232-bridge", feature = "nrf52840"))]
    pub bridge_uart: Option<crate::chip::bridge_uart::BridgeUartHw>,
    /// The environment sensors' I2C bus (SHTC3, BME680), on a board with one, when the
    /// `env-sensors` feature is on.
    #[cfg(all(feature = "env-sensors", feature = "nrf52840"))]
    pub env_i2c: Option<crate::chip::env_i2c::EnvI2cHw>,
}

impl core::fmt::Debug for LoraPins {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("LoraPins")
            .field("rx_en", &self.rx_en.is_some())
            .field("tx_en", &self.tx_en.is_some())
            .field("lna_bypass", &self.lna_bypass.is_some())
            .finish_non_exhaustive()
    }
}

impl core::fmt::Debug for Leds {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Leds")
            .field("shared", &self.shared)
            .finish_non_exhaustive()
    }
}

impl core::fmt::Debug for BatteryHw {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("BatteryHw")
            .field("spec", &self.spec)
            .finish_non_exhaustive()
    }
}

impl core::fmt::Debug for BoardParts {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("BoardParts")
            .field("spec", &self.spec.name)
            .finish_non_exhaustive()
    }
}

/// A board module. The binary picks the board; nothing else names one.
pub trait BoardDef {
    /// The board's description.
    const SPEC: BoardSpec;

    /// The e-paper's width and height, on a board that has one: an image with a frame buffer of
    /// another size (the wrong `epd` feature) does not build.
    const EPD_SIZE: (usize, usize) = (200, 200);

    /// Takes the pins, parking rails and LEDs first, and returns what is left for the chip layer.
    fn take(p: embassy_nrf::Peripherals) -> (BoardParts, ChipParts);
}

/// Drives `pin` to `level` and keeps it driven (`Output` releases the pin when dropped).
pub fn park(parked: &mut Parked, pin: Peri<'static, AnyPin>, level: Level) {
    let out = Output::new(pin, level, embassy_nrf::gpio::OutputDrive::Standard);
    // The capacity covers every board's rails; a full list would be a board-module bug.
    if let Err(out) = parked.push(out) {
        // Leak rather than release the pin: the level must stay.
        core::mem::forget(out);
    }
}

/// The board's wake button as it can be used on this chip now: `None` when it is one of the
/// nRF52840's NFC pins (P0.09, P0.10) and `UICR.NFCPINS` still gives those to the NFC antenna,
/// where the pin can neither be read nor wake the chip. Only reads the UICR: the firmware never
/// programs `NFCPINS` for a button (the RAK3401's radio is the one board that needs it written).
pub fn usable_wake_button(spec: &BoardSpec) -> Option<WakePin> {
    let w = spec.wake_button?;
    #[cfg(feature = "nrf52840")]
    if w.port == 0
        && (w.pin == 9 || w.pin == 10)
        && crate::chip::uicr::nfc_pins_now() != crate::pure::uicr::NfcPins::Gpio
    {
        return None;
    }
    Some(w)
}

/// Drives a pin that `embassy-nrf` does not expose to `level` through the registers (the NFC
/// pins P0.09 and P0.10: exposing them as `Peri`s needs the `nfc-pins-as-gpio` feature, which
/// also writes UICR, and the firmware leaves UICR as the bootloader set it). If UICR still has
/// the pins as NFC antenna inputs, the write has no effect, which is harmless.
pub fn park_raw(port: u8, pin: u8, level: Level) {
    crate::chip::soc::drive_raw(port, pin, level);
}

// --- battery cache --------------------------------------------------------------------------

/// Period of the battery refresh.
pub const BATTERY_PERIOD: Duration = Duration::from_secs(30);

/// Last battery reading in millivolts; 0 means none yet.
static BATTERY_MV: AtomicU16 = AtomicU16::new(0);

/// Asks the board task for a fresh battery reading.
pub static BATTERY_REQUEST: Signal<CriticalSectionRawMutex, ()> = Signal::new();

/// The last battery reading in millivolts, 0 if there is none yet.
pub fn battery_mv_cached() -> u16 {
    BATTERY_MV.load(Ordering::Relaxed)
}

/// Stores a battery reading for [`NrfBoard::battery_mv`].
pub fn publish_battery_mv(mv: u16) {
    BATTERY_MV.store(mv, Ordering::Relaxed);
}

/// The cached storage usage (`GET_BATT_AND_STORAGE`).
static STORAGE: Mutex<CriticalSectionRawMutex, Cell<Option<StorageUsage>>> =
    Mutex::new(Cell::new(None));

/// Caches the storage usage after a storage operation.
pub fn cache_storage_usage(u: StorageUsage) {
    STORAGE.lock(|c| c.set(Some(u)));
}

// --- the roles' view -------------------------------------------------------------------------

/// The roles' view of the board (`embermesh::board::Board`).
#[derive(Debug)]
pub struct NrfBoard {
    spec: &'static BoardSpec,
    boot_mv: u16,
    reset_reason: String<REASON_LEN>,
    /// Why the previous run powered off (`get pwrmgt.bootreason`).
    shutdown_reason: &'static str,
    /// The UF2 bootloader's version token, scanned from flash once at boot.
    bootloader: Option<&'static str>,
    /// The tested generator, for a role's extension.
    tested_rng: TestedRng<NrfEntropy>,
    /// The roles' handle on the GPS task, when the board has a receiver.
    #[cfg(feature = "gps")]
    gps: Option<em_app::gps::GpsHandle>,
}

impl NrfBoard {
    /// A board for `spec`; `reset_reason` is the text of the last reset
    /// ([`crate::pure::reset::reset_reason_text`]).
    pub fn new(spec: &'static BoardSpec, reset_reason: String<REASON_LEN>) -> Self {
        Self {
            spec,
            boot_mv: 0,
            reset_reason,
            tested_rng: crate::RNG.tested_rng(),
            shutdown_reason: "None",
            bootloader: None,
            #[cfg(feature = "gps")]
            gps: None,
        }
    }

    /// The board has a GPS receiver and its task runs: the roles may reach it.
    #[cfg(feature = "gps")]
    pub fn set_gps(&mut self) {
        self.gps = Some(em_app::gps::GpsHandle);
    }

    /// Records why the previous run powered off, from the shutdown marker read at boot.
    pub fn set_shutdown_reason(&mut self, text: &'static str) {
        self.shutdown_reason = text;
    }

    /// Records the bootloader version token read at boot (`get bootloader.ver`; a `gdfu-` token
    /// changes the `start ota` reply).
    pub fn set_bootloader_version(&mut self, v: Option<&'static str>) {
        self.bootloader = v;
    }

    /// Records the battery voltage measured at boot (`get pwrmgt.bootmv`).
    pub fn set_boot_voltage(&mut self, mv: u16) {
        self.boot_mv = mv;
    }
}

impl Board for NrfBoard {
    fn tested_rng(&mut self) -> Option<&mut dyn Rng> {
        Some(&mut self.tested_rng)
    }

    /// `start ota` reboots into the bootloader's OTA DFU mode where the chip has one
    /// (`soc::OTA_REBOOT`: the nRF52; the GDFU bootloader gets its own reply); the nRF54L15 has
    /// none.
    fn ota_start(&mut self) -> OtaStart {
        if crate::chip::soc::OTA_REBOOT {
            embermesh::bootloader::nrf52_ota_start(
                self.bootloader,
                crate::chip::soc::gdfu_target_id(),
            )
        } else {
            OtaStart::Unavailable
        }
    }

    fn ota_stop(&mut self) -> OtaStop {
        OtaStop::NotSupported
    }

    fn bootloader_version(&self) -> Option<&str> {
        self.bootloader
    }

    fn gdfu_bootloader(&mut self) -> GdfuBootloader {
        crate::chip::soc::gdfu_bootloader()
    }

    fn manufacturer(&self) -> &str {
        self.spec.manufacturer
    }

    /// The cached reading, at most one [`BATTERY_PERIOD`] old; asks for a fresh one.
    fn battery_mv(&mut self) -> Option<u16> {
        self.spec.battery?;
        BATTERY_REQUEST.signal(());
        match BATTERY_MV.load(Ordering::Relaxed) {
            0 => None,
            mv => Some(mv),
        }
    }

    fn mcu_temperature_c(&mut self) -> Option<f32> {
        temp::mcu_temperature_c()
    }

    fn external_powered(&mut self) -> Option<bool> {
        crate::chip::soc::external_power()
    }

    #[cfg(feature = "eco")]
    fn set_leds_off(&mut self, off: bool) {
        LEDS_OFF.store(off, Ordering::Relaxed);
    }

    fn reset_reason(&self) -> &str {
        &self.reset_reason
    }

    fn shutdown_reason(&self) -> &str {
        self.shutdown_reason
    }

    fn boot_voltage_mv(&self) -> u16 {
        self.boot_mv
    }

    #[cfg(feature = "gps")]
    fn gps(&self) -> Option<&dyn embermesh::gps::GpsLink> {
        self.gps.as_ref().map(|g| g as &dyn embermesh::gps::GpsLink)
    }

    /// The GPS position for a requester with `TELEM_PERM_LOCATION` (feature `gps`), then the
    /// cached environment-sensor readings for one with `TELEM_PERM_ENVIRONMENT` (feature
    /// `env-sensors`). Never touches a bus: the sensor task keeps the readings current.
    #[cfg(any(feature = "gps", all(feature = "env-sensors", feature = "nrf52840")))]
    fn query_sensors(&mut self, perm_mask: u8, out: &mut embermesh::board::TelemetryLpp) -> bool {
        let mut added = false;
        #[cfg(feature = "gps")]
        {
            added |= self
                .gps
                .as_ref()
                .is_some_and(|g| embermesh::gps::append_location(g, perm_mask, out));
        }
        #[cfg(all(feature = "env-sensors", feature = "nrf52840"))]
        {
            added |= embermesh::environment::append_environment(
                &crate::chip::env_i2c::snapshot(),
                perm_mask,
                Instant::now().as_millis(),
                out,
            );
        }
        added
    }

    fn storage_kb(&self) -> Option<StorageUsage> {
        STORAGE.lock(Cell::get)
    }
}

// --- LEDs -------------------------------------------------------------------------------------

/// The LEDs are active high (the RAK3401); the default is active low. Set once by the board's
/// `take` through [`set_leds_active_high`].
static LEDS_ACTIVE_HIGH: AtomicBool = AtomicBool::new(false);

/// Declares the board's LEDs active high (lit means the pin is high). Call from `take`.
pub fn set_leds_active_high() {
    LEDS_ACTIVE_HIGH.store(true, Ordering::Relaxed);
}

/// The LEDs are disabled (the UI's LED toggle): the heartbeat and TX LED stay dark.
pub static LEDS_OFF: AtomicBool = AtomicBool::new(false);

/// When the message flash ends (the millisecond clock; 0 none), set by [`flash_msg_led`].
static MSG_FLASH_END: AtomicU32 = AtomicU32::new(0);
/// A message flash was started.
static MSG_FLASH_CHANGED: Signal<CriticalSectionRawMutex, ()> = Signal::new();

/// Flashes the heartbeat LED for a new message (ZephCore `ui_led_flash_msg`, 200 ms). The caller
/// decides whether LED modes and the app link allow it; [`LEDS_OFF`] still keeps it dark.
pub fn flash_msg_led() {
    MSG_FLASH_END.store(
        flash_end(Instant::now().as_millis() as u32),
        Ordering::Relaxed,
    );
    MSG_FLASH_CHANGED.signal(());
}

/// Lights or darkens an LED: lit means the pin is low (active low) or high (active high).
fn drive(led: &mut Output<'static>, lit: bool) {
    drive_forced(led, lit, false);
}

/// Like [`drive`]; `force` lights the LED even with the LEDs disabled (the find-me alert).
fn drive_forced(led: &mut Output<'static>, lit: bool, force: bool) {
    let lit = lit && (force || !LEDS_OFF.load(Ordering::Relaxed));
    let high = lit == LEDS_ACTIVE_HIGH.load(Ordering::Relaxed);
    let level = if high { Level::High } else { Level::Low };
    if led.get_output_level() != level {
        crate::btrace!("LED {}", if lit { "on" } else { "off" });
    }
    led.set_level(level);
}

/// Runs the heartbeat and the TX LED. On a board whose one LED does both (the T1), a transmit
/// holds the LED lit and the heartbeat pulse yields to it, as ZephCore's `led_gate`.
#[embassy_executor::task]
pub async fn led_task(mut leds: Leds) -> ! {
    loop {
        // The wrapping millisecond clock; the period divides 2^32 only approximately, which is
        // harmless for a blink.
        let now = Instant::now().as_millis() as u32;
        let tx = TX_LED.load(Ordering::Relaxed);
        let flash_left = flash_left_ms(now, MSG_FLASH_END.load(Ordering::Relaxed));
        let hb = heartbeat_lit(now) || flash_left > 0;
        // The find-me alert strobes the heartbeat LED instead of the heartbeat and the message
        // flash, and shows even with the LEDs disabled; the TX LED is left alone.
        let find_left = em_app::signals::find_left_ms(now);
        let finding = find_left > 0;
        let find = finding && find_lit(now);
        if leds.shared {
            if let Some(led) = leds.heartbeat.as_mut() {
                if finding {
                    drive_forced(led, find || tx, find);
                } else {
                    drive(led, tx || hb);
                }
            }
        } else {
            if let Some(led) = leds.heartbeat.as_mut() {
                if finding {
                    drive_forced(led, find, true);
                } else {
                    drive(led, hb);
                }
            }
            if let Some(led) = leds.radio.as_mut() {
                drive(led, tx);
            }
        }
        // Sleep until the heartbeat changes state or the TX LED changes, whichever is first.
        let phase = now % HEARTBEAT_PERIOD_MS;
        let mut ms = if phase < HEARTBEAT_ON_MS {
            HEARTBEAT_ON_MS - phase
        } else {
            HEARTBEAT_PERIOD_MS - phase
        };
        if flash_left > 0 {
            ms = ms.min(flash_left);
        }
        if finding {
            ms = find_next_change_ms(now).min(find_left);
        }
        let _ = select4(
            Timer::after_millis(u64::from(ms)),
            TX_LED_CHANGED.wait(),
            MSG_FLASH_CHANGED.wait(),
            em_app::signals::FIND_LED.wait(),
        )
        .await;
    }
}
