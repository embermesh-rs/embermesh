//! Board descriptions, the board-owned hardware, the [`EspBoard`] facts for the roles and the LED
//! task.
//!
//! A board module (`boards/*`) describes one board: a [`BoardSpec`] of capability values and a
//! [`BoardDef::take`] that parks every rail and LED first and returns the pins it assigns in
//! [`BoardParts`]. Shared code branches only on the spec.

use core::cell::Cell;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use em_app::{TX_LED, TX_LED_CHANGED, TestedRng};
use em_radio::LoraHwCaps;
use embassy_futures::select::select4;
use embassy_sync::blocking_mutex::Mutex;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::signal::Signal;
use embassy_time::{Instant, Timer};
use embermesh::board::Board;
#[cfg(any(
    feature = "ota-ap",
    feature = "wifi-station",
    feature = "handheld-hotspot"
))]
use embermesh::cli::{OtaStart, OtaStop};
use embermesh::prefs::NodePrefs;
use embermesh::role::RoleKind;
use embermesh::storage::StorageUsage;
use esp_hal::gpio::{AnyPin, Level, Output, OutputConfig};
use heapless::String;
use meshcore::rng::Rng;

use crate::chip::ChipParts;
use crate::chip::battery::BatteryHw;
use crate::chip::rng::EspEntropy;
use crate::chip::temp;
use crate::pure::battery_adc::BatterySpec;
use crate::pure::blink::{
    HEARTBEAT_ON_MS, HEARTBEAT_PERIOD_MS, find_lit, find_next_change_ms, flash_end, flash_left_ms,
    heartbeat_lit,
};
use crate::pure::fan::NtcSpec;
#[cfg(feature = "low-battery")]
use crate::pure::hibernate::host_seen;
use crate::pure::ota_path::{OtaBuild, OtaRole, hotspot_role, station_role};
use crate::pure::reset::REASON_LEN;

pub use crate::pure::board_hw::{ProjectNames, PsramKind, WiredKind};
pub use crate::pure::partition::{OtaParts, Part};

/// What a board is: names and capability values. Shared code branches on these only.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BoardSpec {
    /// Board identifier: the binary name prefix (`"xiao_esp32s3"`, `"rak3112"`, `"heltec_v3"`).
    pub name: &'static str,
    /// The board as `cargo xtask` names it (`"xiao-esp32s3"`, `"rak3112"`): the board field an
    /// OTA package for this board carries.
    pub board_name: &'static str,
    /// Manufacturer string (`ver`, CLI), as ZephCore or upstream MeshCore names the board.
    pub manufacturer: &'static str,
    /// The LoRa front end.
    pub lora: LoraHwCaps,
    /// A LED shows radio activity.
    pub radio_led: bool,
    /// A LED shows the heartbeat.
    pub hb_led: bool,
    /// The LEDs are lit when their pin is high.
    pub leds_active_high: bool,
    /// Battery voltage that counts as full, millivolts.
    pub battery_full_mv: u16,
    /// The RTC GPIO that wakes the chip from deep sleep: pulled up, low when pressed.
    pub wake_button: Option<u8>,
    /// Flash size in bytes: `0x80_0000` or `0x100_0000`.
    pub flash_size: u32,
    /// The bond store window (`0x4000` on both boards).
    pub bonds: Part,
    /// The `/lfs` window (`0x6_0000` on both boards).
    pub lfs: Part,
    /// The OTA windows (`otadata`, `ota_0`, `ota_1`), or `None` for a board without OTA updates.
    pub ota: Option<OtaParts>,
    /// The LoRa chip's NRESET GPIO, driven low before deep sleep.
    pub lora_nreset: u8,
    /// GPIOs driven to a fixed level just before deep sleep, as `(gpio, level)`, after the one a
    /// board only knows at boot ([`BoardParts::off_pin`]).
    pub off_pins: &'static [(u8, Level)],
    /// The SX126x setting a fresh node starts with, dBm, when the board has its own (a FEM adds
    /// its gain to it); `None` for ZephCore's 22. Never above `lora.max_power_dbm`.
    pub default_tx_dbm: Option<i8>,
    /// A fresh node starts with the radio's boosted RX gain on (`radio.rxgain`), as ZephCore does
    /// everywhere; off only on the B&Q Station G2, whose maker and MeshCore say it must be off. A
    /// stored setting always wins.
    pub rx_boost_default: bool,
    /// The PSRAM the board carries: whether and in which mode `early_init` sets it up (in the
    /// builds with feature `psram`).
    pub psram: PsramKind,
    /// The peripheral behind the board's USB connector: the wired link runs on it.
    pub wired: WiredKind,
    /// The app descriptor's project names, for a board whose images carry a board marker
    /// (`embermesh-<alias>-<role>`); `None` for the unmarked `embermesh-<role>`.
    pub marker: Option<&'static ProjectNames>,
    /// Check the chip's embedded PSRAM (eFuse) against [`psram`](Self::psram) before any board
    /// pin is taken, and halt on a chip whose PSRAM bus this image would drive
    /// ([`crate::pure::board_hw::psram_verdict`]). For boards whose images could reach another
    /// board's pin map on the same chip and flash size (the Heltec V3, V4 and V4-R8, the T-Beam 1W,
    /// the Station G2 and the T-Beam Supreme).
    pub efuse_guard: bool,
    /// The battery divider on an ADC1 pad the battery task reads ([`crate::chip::battery`]);
    /// `None` for a board without one, or with its own reading (the T-Deck's `tdeck::battery`, the
    /// T-Beam Supreme's `chip::pmu`).
    pub battery: Option<BatterySpec>,
    /// The PA fan and its thermistor (the LilyGo T-Beam 1W, driven by `crate::fan` in builds with
    /// feature `pa-fan`); `None` for a board without one, which answers the fan commands as an
    /// unknown setting.
    pub fan: Option<NtcSpec>,
}

/// The LoRa radio's SPI bus and pins, type-erased so the radio task is one concrete type for
/// both boards.
pub struct LoraPins {
    /// The SPI master (SPI2 on both boards).
    pub spi: esp_hal::peripherals::SPI2<'static>,
    /// SPI clock.
    pub sck: AnyPin<'static>,
    /// SPI MISO.
    pub miso: AnyPin<'static>,
    /// SPI MOSI.
    pub mosi: AnyPin<'static>,
    /// Chip select (NSS), driven by the SPI device, not the SPI master.
    pub nss: AnyPin<'static>,
    /// NRESET.
    pub reset: AnyPin<'static>,
    /// BUSY.
    pub busy: AnyPin<'static>,
    /// DIO1 (IRQ), pulled down.
    pub dio1: AnyPin<'static>,
    /// RF switch RX enable, if the board has one.
    pub rx_en: Option<AnyPin<'static>>,
    /// A FEM's TX select (the GC1109's CPS), driven low by the board from the start: the radio
    /// driver raises it while transmitting.
    pub tx_en: Option<Output<'static>>,
    /// A FEM's receive-path select (the KCT8103L's CTX), driven low (through the LNA) by the
    /// board from the start: the radio driver raises it while transmitting and while
    /// `radio.fem.rxgain` is off.
    pub lna_bypass: Option<Output<'static>>,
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

/// The LEDs, driven by [`led_task`]; the outputs are created off.
pub struct Leds {
    /// The heartbeat LED.
    pub heartbeat: Option<Output<'static>>,
    /// The radio activity LED.
    pub radio: Option<Output<'static>>,
}

impl core::fmt::Debug for Leds {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Leds")
            .field("heartbeat", &self.heartbeat.is_some())
            .field("radio", &self.radio.is_some())
            .finish()
    }
}

/// Pins parked at a fixed level for the whole run.
pub type Parked = heapless::Vec<Output<'static>, 4>;

/// Pins and peripherals the board module claimed.
pub struct BoardParts {
    /// The board's spec.
    pub spec: &'static BoardSpec,
    /// The LoRa SPI bus and pins.
    pub lora: LoraPins,
    /// The LEDs.
    pub leds: Leds,
    /// The wake button, if the board has one (the deep-sleep wake source).
    pub wake: Option<AnyPin<'static>>,
    /// Rails and other pins held at a fixed level. Only here to stay driven.
    pub parked: Parked,
    /// UART0's TX and RX pins, on a board whose wired link is UART0 ([`WiredKind::Uart0`]).
    pub uart0_pins: Option<Uart0Pins>,
    /// A pin driven to a fixed level just before deep sleep that the board only knows at boot
    /// (the Heltec V4's FEM control line, after its probe), held before the spec's `off_pins`.
    pub off_pin: Option<(u8, Level)>,
    /// The battery divider's pins, on a board whose spec has a [`BoardSpec::battery`].
    pub battery: Option<BatteryHw>,
    /// The PA fan's output and thermistor pad, on a board whose spec has a [`BoardSpec::fan`].
    #[cfg(feature = "pa-fan")]
    pub fan: Option<crate::fan::FanHw>,
    /// The RS-232 bridge's UART (feature `rs232-bridge`), on a board that has one.
    #[cfg(feature = "rs232-bridge")]
    pub bridge_uart: Option<crate::bridge::uart::BridgeUartHw>,
}

/// The pins of a wired link on UART0.
pub struct Uart0Pins {
    /// TX (GPIO43 on every ESP32-S3 board: UART0's default).
    pub tx: AnyPin<'static>,
    /// RX (GPIO44).
    pub rx: AnyPin<'static>,
}

impl core::fmt::Debug for Uart0Pins {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Uart0Pins").finish_non_exhaustive()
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

    /// Takes the pins, parking rails and LEDs first, and returns what is left for the chip layer.
    fn take(p: esp_hal::peripherals::Peripherals) -> (BoardParts, ChipParts);

    /// Logs what [`take`](Self::take) found (a probe's result), once the logger is up. Nothing
    /// by default.
    fn log_boot() {}
}

/// Drives `pin` to `level` and keeps the driver in `parked` for the whole run.
pub fn park(parked: &mut Parked, pin: AnyPin<'static>, level: Level) {
    let out = Output::new(pin, level, OutputConfig::default());
    // The capacity covers every board's rails; a full list would be a board-module bug. esp-hal's
    // `Output` has no `Drop`, so a driver that does not fit still leaves the pin driven.
    let _ = parked.push(out);
}

// --- storage cache ----------------------------------------------------------------------------

/// The cached storage usage (`GET_BATT_AND_STORAGE`).
static STORAGE: Mutex<CriticalSectionRawMutex, Cell<Option<StorageUsage>>> =
    Mutex::new(Cell::new(None));

/// Caches the storage usage after a storage operation.
pub fn cache_storage_usage(u: StorageUsage) {
    STORAGE.lock(|c| c.set(Some(u)));
}

// --- OTA ---------------------------------------------------------------------------------------

/// `kind` as far as WiFi OTA is concerned.
const fn ota_role(kind: RoleKind) -> OtaRole {
    match kind {
        RoleKind::Companion => OtaRole::Companion,
        RoleKind::Repeater => OtaRole::Repeater,
        RoleKind::RoomServer => OtaRole::RoomServer,
        RoleKind::Observer => OtaRole::Observer,
        RoleKind::Sensor | RoleKind::KissModem => OtaRole::Other,
    }
}

/// Whether `kind` takes WiFi OTA updates through the hotspot (a reboot into the OTA mode) in this
/// image: the companion, the repeater and the room server, in an image with the hotspot code
/// (`ota-ap`). See [`crate::pure::ota_path`].
pub const fn ota_ap_role(kind: RoleKind) -> bool {
    hotspot_role(ota_role(kind), OtaBuild::current())
}

/// Whether `kind` takes WiFi OTA updates through the upload page on its WiFi station in this
/// image: the observer, and the repeater and room server of the uplink images (`wifi` without
/// `ota-ap`). See [`crate::pure::ota_path`].
pub const fn ota_sta_role(kind: RoleKind) -> bool {
    station_role(ota_role(kind), OtaBuild::current())
}

// The handheld (`handheld-ota`) has neither OTA path: its companion's `start ota` answers that
// the build has no OTA, as before the handheld had WiFi. An update there is installed only by a
// decision on the device (`crate::handheld::ota`), never by a reboot into the OTA hotspot that
// any companion or Bluetooth client could ask for.
#[cfg(feature = "handheld-ota")]
const _: () = assert!(
    !ota_ap_role(RoleKind::Companion) && !ota_sta_role(RoleKind::Companion),
    "the handheld must not offer `start ota`"
);

/// The network (the WiFi station) was started this boot: always on the observer, on the repeater
/// and room server only with `uplink.enable on` (read at boot). Set by [`note_station_on`].
#[cfg(feature = "wifi-station")]
static STATION_ON: AtomicBool = AtomicBool::new(false);

/// Records that the network was started this boot (also when its start then failed: `start ota`
/// then reports the upload page down, not the uplink off).
#[cfg(feature = "wifi-station")]
pub fn note_station_on() {
    STATION_ON.store(true, Ordering::Release);
}

/// The `ota.ap` pref, kept current by the mesh hooks after every step ([`note_ota_prefs`]).
#[cfg(feature = "ota")]
static OTA_AP_MODE: core::sync::atomic::AtomicU8 = core::sync::atomic::AtomicU8::new(0);

/// Records the `ota.ap` pref of `prefs`, for `start ota`.
#[cfg(feature = "ota")]
pub fn note_ota_prefs(prefs: &NodePrefs) {
    OTA_AP_MODE.store(prefs.ota_ap, Ordering::Relaxed);
}

/// Whether this build takes unsigned updates (a dev build: no OTA key built in).
#[cfg(any(feature = "ota-ap", feature = "wifi-station"))]
fn dev_build() -> bool {
    matches!(
        crate::chip::ota::key_policy(),
        embermesh::ota_image::KeyPolicy::DevUnsigned
    )
}

#[cfg(all(feature = "ota-ap", not(feature = "coex-spike-sta-ota")))]
const _: () = assert!(crate::net::softap::KEY_LEN == embermesh::cli::OTA_AP_KEY_LEN);
#[cfg(feature = "handheld-hotspot")]
const _: () = assert!(crate::net::softap::KEY_LEN == embermesh::cli::OTA_AP_KEY_LEN);

/// Whether the slot writer could take an update now (`chip::ota::update_possible`), as the
/// `start ota` error otherwise: [`OTA_ERR_REFUSED`] for a node that refuses OTA,
/// [`OTA_ERR_NOT_RUNNING`] for the rest (logged).
#[cfg(any(feature = "ota-ap", feature = "wifi-station"))]
fn ota_possible() -> Result<(), OtaStart> {
    use crate::chip::ota::OtaError;
    crate::chip::ota::update_possible().map_err(|e| {
        log::warn!("ota: start refused: {e}");
        OtaStart::WifiError(match e {
            OtaError::Refused => OTA_ERR_REFUSED,
            _ => OTA_ERR_NOT_RUNNING,
        })
    })
}

/// A fresh one-session WPA2 key: a seed from the key-grade TRNG, kept in the retained block for
/// the OTA-mode boot, and the key derived from it. `None` if the TRNG is not usable.
#[cfg(all(feature = "ota-ap", not(feature = "coex-spike-sta-ota")))]
fn new_ota_key() -> Option<embermesh::cli::OtaApKey> {
    use meshcore::rng::Rng as _;
    use zeroize::Zeroize as _;
    let mut rng = crate::RNG.confirm().ok()?;
    let mut bytes = [0u8; 12];
    rng.fill_bytes(&mut bytes);
    let mut seed = crate::net::softap::seed_of(&bytes);
    bytes.zeroize();
    crate::chip::retained::set_ota_key(seed);
    let key = crate::net::softap::passphrase(seed);
    seed.zeroize();
    Some(embermesh::cli::OtaApKey(key))
}

/// Without OTA there is nothing to record.
#[cfg(not(feature = "ota"))]
pub fn note_ota_prefs(_prefs: &NodePrefs) {}

/// The observer's `start ota` without a WiFi address (`EINPROGRESS`: still joining).
pub const OTA_ERR_NO_LEASE: i32 = -115;
/// `start ota` refused: OTA is refused on this node (its identity key is the OTA key; `EPERM`).
pub const OTA_ERR_REFUSED: i32 = -1;
/// The upload page or the hotspot is not running (it failed to start), the TRNG refused a key,
/// or no update can be taken now: no OTA layout, an update already installed in this run, the
/// running image not confirmed yet, `otadata` unreadable (`EIO`).
pub const OTA_ERR_NOT_RUNNING: i32 = -5;

// --- the roles' view -------------------------------------------------------------------------

/// Milliseconds between two looks at the USB start-of-frame counter, which moves every one.
#[cfg(feature = "low-battery")]
const SOF_WAIT_MS: u64 = 3;

/// The roles' view of the board (`embermesh::board::Board`).
#[derive(Debug)]
pub struct EspBoard {
    spec: &'static BoardSpec,
    reset_reason: String<REASON_LEN>,
    /// Why the previous run powered off (`get pwrmgt.bootreason`).
    shutdown_reason: &'static str,
    /// The role this image runs (what `start ota` does).
    kind: RoleKind,
    /// This boot runs the OTA mode (the hotspot instead of BLE).
    ota_mode: bool,
    /// The tested generator, for a role's extension.
    tested_rng: TestedRng<EspEntropy>,
    /// The roles' handle on the GPS task, when the board has a receiver (the T-Deck).
    #[cfg(feature = "tdeck-ui")]
    gps: Option<em_app::gps::GpsHandle>,
}

impl EspBoard {
    /// A board for `spec`; `reset_reason` is the text of the last reset
    /// ([`crate::pure::reset::reset_reason_text_por`]). `kind` is the image's role; `ota_mode`
    /// says this boot runs the OTA mode.
    pub fn new(
        spec: &'static BoardSpec,
        reset_reason: String<REASON_LEN>,
        kind: RoleKind,
        ota_mode: bool,
    ) -> Self {
        Self {
            spec,
            reset_reason,
            tested_rng: crate::RNG.tested_rng(),
            shutdown_reason: "None",
            kind,
            ota_mode,
            #[cfg(feature = "tdeck-ui")]
            gps: None,
        }
    }

    /// The board has a GPS receiver and its task runs: the roles may reach it.
    #[cfg(feature = "tdeck-ui")]
    pub fn set_gps(&mut self) {
        self.gps = Some(em_app::gps::GpsHandle);
    }

    /// The role this image runs.
    pub fn role_kind(&self) -> RoleKind {
        self.kind
    }

    /// Whether this boot runs the OTA mode.
    pub fn ota_mode(&self) -> bool {
        self.ota_mode
    }

    /// Records why the previous run powered off, from the shutdown marker read at boot.
    pub fn set_shutdown_reason(&mut self, text: &'static str) {
        self.shutdown_reason = text;
    }
}

impl Board for EspBoard {
    fn tested_rng(&mut self) -> Option<&mut dyn Rng> {
        Some(&mut self.tested_rng)
    }

    fn manufacturer(&self) -> &str {
        self.spec.manufacturer
    }

    /// The XIAO has no divider, and the RAK3112's is on ADC1, which the entropy source holds for
    /// the whole run: not read. The T-Deck (feature `tdeck-ui`), the Heltec boards and the
    /// T-Beam 1W ([`BoardSpec::battery`]) borrow ADC1 for their reading, the T-Beam Supreme
    /// (feature `axp2101`) asks its power chip: the last one, at most 30 s old.
    fn battery_mv(&mut self) -> Option<u16> {
        #[cfg(feature = "tdeck-ui")]
        if let Some(mv) = crate::tdeck::battery::mv() {
            return Some(mv);
        }
        #[cfg(feature = "axp2101")]
        if let Some(mv) = crate::chip::pmu::battery_mv() {
            return Some(mv);
        }
        crate::chip::battery::mv()
    }

    fn mcu_temperature_c(&mut self) -> Option<f32> {
        temp::mcu_temperature_c()
    }

    /// The T-Beam 1W's PA fan ([`BoardSpec::fan`]), as its task last decided.
    #[cfg(feature = "pa-fan")]
    fn fan_status(&mut self) -> Option<embermesh::board::FanStatus> {
        self.spec.fan.map(|_| crate::fan::status())
    }

    fn external_powered(&mut self) -> Option<bool> {
        // Only the T-Deck can tell: its battery reading tells USB from the cell.
        #[cfg(feature = "tdeck-ui")]
        return crate::tdeck::battery::external();
        #[cfg(not(feature = "tdeck-ui"))]
        None
    }

    /// The start-of-frame counter moves while a USB host has the bus up. Not on a board behind a
    /// USB-to-UART bridge (the Heltec V3), whose own USB port has no connector.
    #[cfg(feature = "low-battery")]
    fn usb_host_present(&mut self) -> bool {
        if self.spec.wired != WiredKind::UsbJtag {
            return false;
        }
        let first = crate::chip::wired::sof_frame();
        embassy_time::block_for(embassy_time::Duration::from_millis(SOF_WAIT_MS));
        host_seen(first, crate::chip::wired::sof_frame())
    }

    /// The OTA mode ends by itself (`net::ota_http::OTA_LIMIT_S`), and so does an upload to the page
    /// of the uplink images.
    #[cfg(feature = "low-battery")]
    fn update_running(&mut self) -> bool {
        #[cfg(feature = "ota")]
        if crate::net::ota_http::OTA.is_uploading() {
            return true;
        }
        self.ota_mode
    }

    #[cfg(feature = "eco")]
    fn set_leds_off(&mut self, off: bool) {
        LEDS_OFF.store(off, Ordering::Relaxed);
    }

    fn reset_reason(&self) -> &str {
        &self.reset_reason
    }

    /// `get pm` (feature `light-sleep`).
    #[cfg(feature = "light-sleep")]
    fn pm_stats(&mut self, out: &mut dyn core::fmt::Write) -> bool {
        crate::light_sleep_role(self.kind) && crate::power::write_pm(out)
    }

    #[cfg(feature = "light-sleep")]
    fn pm_set_powersaving(&mut self, on: bool) {
        crate::power::set_enabled(on);
    }

    #[cfg(feature = "light-sleep")]
    fn pm_window_remaining_s(&self) -> u32 {
        crate::power::window_remaining_s()
    }

    fn shutdown_reason(&self) -> &str {
        self.shutdown_reason
    }

    fn storage_kb(&self) -> Option<StorageUsage> {
        STORAGE.lock(Cell::get)
    }

    /// The T-Deck's receiver (feature `tdeck-ui`), as on the nRF boards with one.
    #[cfg(feature = "tdeck-ui")]
    fn gps(&self) -> Option<&dyn embermesh::gps::GpsLink> {
        self.gps.as_ref().map(|g| g as &dyn embermesh::gps::GpsLink)
    }

    /// The GPS position for a requester with `TELEM_PERM_LOCATION` (the T-Deck), as on the nRF
    /// boards with a receiver.
    #[cfg(feature = "tdeck-ui")]
    fn query_sensors(&mut self, perm_mask: u8, out: &mut embermesh::board::TelemetryLpp) -> bool {
        self.gps
            .as_ref()
            .is_some_and(|g| embermesh::gps::append_location(g, perm_mask, out))
    }

    /// The companion's WiFi station has a lease (feature `companion-wifi`; `get wifi.status`).
    #[cfg(feature = "companion-wifi")]
    fn wifi_connected(&self) -> bool {
        crate::net::link_ready()
    }

    /// The companion's WiFi station address as `a.b.c.d` (feature `companion-wifi`;
    /// `get wifi.ip`).
    #[cfg(feature = "companion-wifi")]
    fn wifi_ip(&self, out: &mut dyn core::fmt::Write) -> bool {
        match crate::net::sta_addr() {
            Some([a, b, c, d]) => write!(out, "{a}.{b}.{c}.{d}").is_ok(),
            None => false,
        }
    }

    /// The access point roles reboot into the OTA mode (`WifiStarted` with the hotspot's
    /// address, and its one-session WPA2 key when `ota.ap` is `password`); in that mode
    /// `start ota` says it is already active (it does not extend the mode's time limit). The
    /// observer, and the repeater and room server of the uplink images, open the upload page on
    /// their station address; with the uplink off this boot, or no address yet, the uplink images
    /// say which settings it needs. The sensor and the KISS modem have none. A dev build (no OTA key) on an unauthenticated network warns in the reply and the
    /// log. The key is never logged. Not in the handheld build (`handheld-ota`, which has
    /// neither path): there the board's default answers that the build has no OTA, or, with
    /// `handheld-hotspot`, the hotspot's `ota_start` below does.
    #[cfg(any(feature = "ota-ap", feature = "wifi-station"))]
    fn ota_start(&mut self) -> OtaStart {
        #[cfg(feature = "wifi-station")]
        use crate::net::ota_http::OTA;
        #[cfg(all(feature = "ota-ap", not(feature = "coex-spike-sta-ota")))]
        use crate::net::softap::{AP_ADDR, AP_MODE_PASSWORD};
        #[cfg(any(feature = "ota-ap", feature = "wifi-station"))]
        let dev = dev_build();
        // The observer image has no hotspot code (no `ota-ap`); `ota_ap_role` is false for it.
        // coex-spike: `coex-spike-sta-ota` has no hotspot.
        #[cfg(all(feature = "ota-ap", not(feature = "coex-spike-sta-ota")))]
        if ota_ap_role(self.kind) {
            if self.ota_mode {
                // The hotspot failed to start this boot (the node reboots by itself).
                if !crate::net::softap::ap_up() {
                    return OtaStart::WifiError(OTA_ERR_NOT_RUNNING);
                }
                return OtaStart::WifiAlready;
            }
            // No reboot into an OTA mode that could not take an update.
            if let Err(e) = ota_possible() {
                return e;
            }
            if OTA_AP_MODE.load(Ordering::Relaxed) == AP_MODE_PASSWORD {
                let Some(key) = new_ota_key() else {
                    log::error!("ota: no session key (entropy source refused)");
                    return OtaStart::WifiError(OTA_ERR_NOT_RUNNING);
                };
                log::info!("ota: rebooting into the OTA mode (WPA2 hotspot)");
                return OtaStart::WifiStarted {
                    addr: AP_ADDR,
                    reboot: true,
                    wpa2_key: Some(key),
                    unsigned: false,
                };
            }
            // An open hotspot: drop any seed a `start ota` left without rebooting.
            let _ = crate::chip::retained::take_ota_key();
            if dev {
                log::warn!(
                    "ota: dev build: the open hotspot accepts unsigned updates from anyone in range"
                );
            }
            return OtaStart::WifiStarted {
                addr: AP_ADDR,
                reboot: true,
                wpa2_key: None,
                unsigned: dev,
            };
        }
        if !ota_sta_role(self.kind) {
            return OtaStart::Unavailable;
        }
        #[cfg(feature = "wifi-station")]
        {
            use crate::pure::ota_path::{StaOta, StaState, sta_ota_start};
            let state = StaState {
                station_on: STATION_ON.load(Ordering::Acquire),
                page_running: OTA.is_running(),
                // Already open, or an update was just installed: no new window.
                open_or_done: OTA.is_enabled() || OTA.is_done(),
                addr: crate::net::sta_addr(),
            };
            match sta_ota_start(&state, ota_possible) {
                Err(e) => e,
                // The repeater and room server with the uplink off this boot.
                Ok(StaOta::StationOff) => OtaStart::WifiStationOff,
                Ok(StaOta::PageDown) => OtaStart::WifiError(OTA_ERR_NOT_RUNNING),
                Ok(StaOta::Already) => OtaStart::WifiAlready,
                Ok(StaOta::Open(addr)) => {
                    OTA.enable();
                    if dev {
                        log::warn!(
                            "ota: dev build: the upload page accepts unsigned updates from the LAN"
                        );
                    }
                    OtaStart::WifiStarted {
                        addr,
                        reboot: false,
                        wpa2_key: None,
                        unsigned: dev,
                    }
                }
                // The observer keeps its errno reply; the uplink images name the settings.
                Ok(StaOta::NoAddress) if self.kind == RoleKind::Observer => {
                    OtaStart::WifiError(OTA_ERR_NO_LEASE)
                }
                Ok(StaOta::NoAddress) => OtaStart::WifiNoAddress,
            }
        }
        #[cfg(not(feature = "wifi-station"))]
        OtaStart::Unavailable
    }

    /// The handheld's live hotspot (feature `handheld-hotspot`): `start ota` opens a WPA2
    /// hotspot window with a fresh key and code, only when nothing else runs (a window the user
    /// opened, a session, a staged image or a download: error -5), and says it is already active
    /// for the hotspot it opened. The reply carries the key; the code is on the device's screen
    /// only. The key is never logged.
    #[cfg(feature = "handheld-hotspot")]
    fn ota_start(&mut self) -> OtaStart {
        self.ota_start_from(false)
    }

    /// As `ota_start`, from the app link when `app_link`: refused (error -5, as for a busy
    /// flow) while the Bluetooth PIN is the default, because the reply carries the WPA2 key.
    #[cfg(feature = "handheld-hotspot")]
    fn ota_start_from(&mut self, app_link: bool) -> OtaStart {
        use crate::handheld::ota::{HotspotStart, Opener, hotspot};
        use crate::pure::handheld_ota::hotspot::cli_start_allowed;
        // Both PIN facts come from one place; `cli_start_allowed` takes them apart for tests.
        let default = crate::handheld::ble_ota::pin_is_default();
        if !cli_start_allowed(app_link, default, default) {
            log::info!("ota: start ota refused over the app link: default Bluetooth PIN");
            return OtaStart::WifiError(OTA_ERR_NOT_RUNNING);
        }
        match hotspot(Opener::Cli, true) {
            HotspotStart::Started { key } => {
                log::info!("ota: hotspot window opened from the CLI");
                OtaStart::WifiStarted {
                    addr: crate::net::softap::AP_ADDR,
                    reboot: false,
                    wpa2_key: Some(embermesh::cli::OtaApKey(*key)),
                    unsigned: matches!(
                        crate::chip::ota::key_policy(),
                        embermesh::ota_image::KeyPolicy::DevUnsigned
                    ),
                }
            }
            HotspotStart::Already => OtaStart::WifiAlready,
            r @ (HotspotStart::Busy
            | HotspotStart::Refused(_)
            | HotspotStart::NoEntropy
            | HotspotStart::Stopped
            | HotspotStart::NotActive) => {
                log::info!("ota: start ota refused: {r:?}");
                OtaStart::WifiError(OTA_ERR_NOT_RUNNING)
            }
        }
    }

    /// The handheld's live hotspot: `stop ota` closes only the hotspot window `start ota`
    /// opened, and not while an upload runs.
    #[cfg(feature = "handheld-hotspot")]
    fn ota_stop(&mut self) -> OtaStop {
        use crate::handheld::ota::{HotspotStart, Opener, hotspot};
        match hotspot(Opener::Cli, false) {
            HotspotStart::Stopped => OtaStop::WifiStopped { reboot: false },
            _ => OtaStop::NotActive,
        }
    }

    /// The access point roles leave the OTA mode by a reboot; the station roles (the observer,
    /// the uplink images) close their page.
    #[cfg(any(feature = "ota-ap", feature = "wifi-station"))]
    fn ota_stop(&mut self) -> OtaStop {
        use crate::net::ota_http::OTA;
        if ota_ap_role(self.kind) {
            return if self.ota_mode {
                OTA.disable();
                OtaStop::WifiStopped { reboot: true }
            } else {
                OtaStop::NotActive
            };
        }
        if !ota_sta_role(self.kind) {
            return OtaStop::NotSupported;
        }
        if OTA.is_enabled() {
            OTA.disable();
            OtaStop::WifiStopped { reboot: false }
        } else {
            OtaStop::NotActive
        }
    }
}

// --- LEDs -------------------------------------------------------------------------------------

/// The LEDs are active high. Set once by [`led_task`] from the spec.
static LEDS_ACTIVE_HIGH: AtomicBool = AtomicBool::new(false);

/// The LEDs are disabled (the `leds_disabled` pref): the heartbeat and TX LED stay dark.
pub static LEDS_OFF: AtomicBool = AtomicBool::new(false);

/// When the message flash ends (the millisecond clock; 0 none), set by [`flash_msg_led`].
static MSG_FLASH_END: AtomicU32 = AtomicU32::new(0);
/// A message flash was started.
static MSG_FLASH_CHANGED: Signal<CriticalSectionRawMutex, ()> = Signal::new();

/// Flashes the heartbeat LED for a new message (ZephCore `ui_led_flash_msg`, 200 ms).
pub fn flash_msg_led() {
    MSG_FLASH_END.store(
        flash_end(Instant::now().as_millis() as u32),
        Ordering::Relaxed,
    );
    MSG_FLASH_CHANGED.signal(());
}

/// Lights or darkens an LED.
fn drive(led: &mut Output<'static>, lit: bool) {
    drive_forced(led, lit, false);
}

/// Like [`drive`]; `force` lights the LED even with the LEDs disabled (the find-me alert).
fn drive_forced(led: &mut Output<'static>, lit: bool, force: bool) {
    let lit = lit && (force || !LEDS_OFF.load(Ordering::Relaxed));
    let high = lit == LEDS_ACTIVE_HIGH.load(Ordering::Relaxed);
    led.set_level(if high { Level::High } else { Level::Low });
}

/// Declares the LEDs active high (lit means the pin is high). Called by a board's `take`.
pub fn set_leds_active_high(on: bool) {
    LEDS_ACTIVE_HIGH.store(on, Ordering::Relaxed);
}

/// Runs the heartbeat and the TX LED, with the same rules as the nRF boards.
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
        if let Some(led) = leds.heartbeat.as_mut() {
            if finding {
                drive_forced(led, find_lit(now), true);
            } else {
                drive(led, hb);
            }
        }
        if let Some(led) = leds.radio.as_mut() {
            drive(led, tx);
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
