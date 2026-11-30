//! Board descriptions, the board-owned hardware, the [`EspBoard`] facts for the roles and the LED
//! task.
//!
//! A board module (`boards/*`) describes one board: a [`BoardSpec`] of capability values and a
//! [`BoardDef::take`] that parks every rail and LED first and returns the pins it assigns in
//! [`BoardParts`]. Shared code branches only on the spec.

use core::cell::Cell;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use em_app::{TX_LED, TX_LED_CHANGED};
use em_radio::LoraHwCaps;
use embassy_futures::select::select3;
use embassy_sync::blocking_mutex::Mutex;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::signal::Signal;
use embassy_time::{Instant, Timer};
use embermesh::board::Board;
use embermesh::storage::StorageUsage;
use esp_hal::gpio::{AnyPin, Level, Output, OutputConfig};
use heapless::String;

use crate::chip::ChipParts;
use crate::chip::temp;
use crate::pure::blink::{
    HEARTBEAT_ON_MS, HEARTBEAT_PERIOD_MS, flash_end, flash_left_ms, heartbeat_lit,
};
use crate::pure::reset::REASON_LEN;

pub use crate::pure::partition::Part;

/// What a board is: names and capability values. Shared code branches on these only.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BoardSpec {
    /// Board identifier: `"xiao_esp32s3"` or `"rak3112"` (the binary name prefix).
    pub name: &'static str,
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
    /// The LoRa chip's NRESET GPIO, driven low before deep sleep.
    pub lora_nreset: u8,
    /// GPIOs driven to a fixed level just before deep sleep, as `(gpio, level)`.
    pub off_pins: &'static [(u8, Level)],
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
}

impl core::fmt::Debug for LoraPins {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("LoraPins")
            .field("rx_en", &self.rx_en.is_some())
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

// --- the roles' view -------------------------------------------------------------------------

/// The roles' view of the board (`embermesh::board::Board`).
#[derive(Debug)]
pub struct EspBoard {
    spec: &'static BoardSpec,
    reset_reason: String<REASON_LEN>,
    /// Why the previous run powered off (`get pwrmgt.bootreason`).
    shutdown_reason: &'static str,
}

impl EspBoard {
    /// A board for `spec`; `reset_reason` is the text of the last reset
    /// ([`crate::pure::reset::reset_reason_text_por`]).
    pub fn new(spec: &'static BoardSpec, reset_reason: String<REASON_LEN>) -> Self {
        Self {
            spec,
            reset_reason,
            shutdown_reason: "None",
        }
    }

    /// Records why the previous run powered off, from the shutdown marker read at boot.
    pub fn set_shutdown_reason(&mut self, text: &'static str) {
        self.shutdown_reason = text;
    }
}

impl Board for EspBoard {
    fn manufacturer(&self) -> &str {
        self.spec.manufacturer
    }

    /// No board measures its battery yet: the XIAO has no divider, and the RAK3112's is on ADC1,
    /// which the entropy source holds for the whole run.
    fn battery_mv(&mut self) -> Option<u16> {
        None
    }

    fn mcu_temperature_c(&mut self) -> Option<f32> {
        temp::mcu_temperature_c()
    }

    fn external_powered(&mut self) -> Option<bool> {
        None
    }

    fn reset_reason(&self) -> &str {
        &self.reset_reason
    }

    fn shutdown_reason(&self) -> &str {
        self.shutdown_reason
    }

    fn storage_kb(&self) -> Option<StorageUsage> {
        STORAGE.lock(Cell::get)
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
    let lit = lit && !LEDS_OFF.load(Ordering::Relaxed);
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
        if let Some(led) = leds.heartbeat.as_mut() {
            drive(led, hb);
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
        let _ = select3(
            Timer::after_millis(u64::from(ms)),
            TX_LED_CHANGED.wait(),
            MSG_FLASH_CHANGED.wait(),
        )
        .await;
    }
}
