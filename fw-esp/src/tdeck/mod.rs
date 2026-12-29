//! The T-Deck's own hardware (feature `tdeck-ui`): the ST7789 display on the SPI2 it shares with
//! the radio ([`st7789`], `chip::shared_spi`) running the on-device UI ([`ui_task`]), the keyboard
//! and trackball ([`input`]), the touch panel ([`touch`]), the GPS receiver's UART ([`gps`]), the
//! microSD card store ([`sd_task`];
//! [`sd_console`] adds `sd ...` commands to the USB console of the dev and bench builds), and the
//! bench builds' test picture with its redraw timings (`bench`).
//!
//! The board module hands the pins over through [`provide_hw`] when it takes them. The boot calls
//! [`start_display`] as soon as the shared bus is set up (with the radio's build, before the role
//! boots), so the boot splash shows early: the display task waits until the power rail has been
//! up for [`POWER_SETTLE_MS`], puts the SD card into SPI mode ([`wake_card_once`]) and draws the
//! first frame. [`start`] starts the rest (input, bus statistics, storage) with the radio
//! service. On a board that handed nothing over (any other board in a `tdeck-ui` build) both do
//! nothing.

// Lua apps (`lua-apps`), their screen, and the test apps on the console (bench only).
#[cfg(feature = "lua-bench")]
pub mod app_bench;
// The apps on the card: the storage task's side, and the list and the approvals for the UI.
#[cfg(feature = "lua-apps")]
pub mod app_card;
#[cfg(feature = "lua-apps")]
pub mod app_screen;
#[cfg(feature = "lua-apps")]
pub mod app_shelf;
#[cfg(feature = "lua-apps")]
pub mod app_times;
#[cfg(feature = "lua-apps")]
pub mod app_volume;
#[cfg(feature = "lua-apps")]
pub mod apps;
pub mod backlight;
pub mod battery;
// The test picture, only in the builds that show it.
#[cfg(any(feature = "verbose-logs", feature = "ui-stress"))]
pub mod bench;
pub mod gps;
pub mod input;
#[cfg(feature = "lua-apps")]
pub mod main_load;
// The update controller's capability for the UI's decisions (`handheld-ota`).
#[cfg(feature = "handheld-ota")]
pub mod ota_cap;
// The update bench's console hooks (`ota-bench`; bench only, never in an image for use).
#[cfg(feature = "ota-bench")]
pub mod ota_bench;
// `ui shot` of the update bench: a picture of what the UI draws (`ota-bench`; bench only).
#[cfg(feature = "ota-bench")]
pub mod ota_shot;
#[cfg(any(feature = "verbose-logs", feature = "sd-bench"))]
pub mod sd_console;
pub mod sd_task;
// The loudspeaker, for apps and the sample of their volume (`lua-apps`).
#[cfg(feature = "lua-apps")]
pub mod sound;
pub mod st7789;
pub mod strips;
pub mod sysinfo;
pub mod touch;
pub mod ui_task;
// The update flow of the UI (`handheld-ota`).
#[cfg(feature = "handheld-ota")]
pub mod update;

use core::cell::RefCell;
use core::sync::atomic::{AtomicBool, Ordering};

use embassy_executor::Spawner;
use embassy_sync::blocking_mutex::Mutex;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::signal::Signal;
use embassy_time::{Instant, Timer};
use esp_hal::gpio::{AnyPin, Input, Output};
use esp_hal::peripherals::I2C0;
use log::{error, info};
use static_cell::StaticCell;

/// How long the peripheral rail must have been up before the radio, the display or the keyboard
/// is used (LilyGo's examples wait 500 ms, others 1000 ms).
pub const POWER_SETTLE_MS: u64 = 600;

/// The T-Deck pins and peripherals beyond the radio's, from the board module.
pub struct TdeckHw {
    /// The peripheral power rail (GPIO10), driven high.
    pub power: Output<'static>,
    /// The display backlight (GPIO42), off until the first frame is drawn.
    pub backlight: Output<'static>,
    /// The touch controller's interrupt line (GPIO16), an input handed to the touch driver.
    pub touch_int: Input<'static>,
    /// The display's chip select (GPIO12), driven high from the board's start: the radio uses
    /// the shared bus before the display task runs.
    pub tft_cs: Output<'static>,
    /// The display's data/command line (GPIO11).
    pub tft_dc: AnyPin<'static>,
    /// The keyboard's I2C controller.
    pub i2c: I2C0<'static>,
    /// I2C SDA (GPIO18).
    pub sda: AnyPin<'static>,
    /// I2C SCL (GPIO8).
    pub scl: AnyPin<'static>,
    /// Trackball up (GPIO3).
    pub ball_up: AnyPin<'static>,
    /// Trackball down (GPIO15).
    pub ball_down: AnyPin<'static>,
    /// Trackball left (GPIO1).
    pub ball_left: AnyPin<'static>,
    /// Trackball right (GPIO2).
    pub ball_right: AnyPin<'static>,
    /// Trackball click (GPIO0, the boot button).
    pub click: AnyPin<'static>,
}

impl core::fmt::Debug for TdeckHw {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("TdeckHw").finish_non_exhaustive()
    }
}

/// When the UI last had input (the 64-bit ms clock since boot, which never wraps), for the
/// storage task's idle check. A lock, not an atomic: the chip has no 64-bit atomics.
static LAST_INPUT_MS: Mutex<CriticalSectionRawMutex, core::cell::Cell<u64>> =
    Mutex::new(core::cell::Cell::new(0));

/// Records an input event now (the UI task).
pub fn note_input() {
    let now = Instant::now().as_millis();
    LAST_INPUT_MS.lock(|t| t.set(now));
}

/// When the UI last had input (ms since boot; 0 before the first).
pub fn last_input_ms() -> u64 {
    LAST_INPUT_MS.lock(core::cell::Cell::get)
}

/// The hardware from the board module, until [`start_display`] takes it.
static HW: Mutex<CriticalSectionRawMutex, RefCell<Option<TdeckHw>>> =
    Mutex::new(RefCell::new(None));

/// The input hardware, from [`start_display`] until [`start`] takes it.
static INPUT_HW: Mutex<CriticalSectionRawMutex, RefCell<Option<input::InputParts>>> =
    Mutex::new(RefCell::new(None));

/// The SD card was put into SPI mode (or found absent) once.
static CARD_WOKEN: AtomicBool = AtomicBool::new(false);

/// The screen is on (the UI task's `Ui::screen_on`); on from boot, for the splash.
static SCREEN_ON: AtomicBool = AtomicBool::new(true);

/// The UI task reports the screen's state after each turn.
pub fn set_screen_on(on: bool) {
    SCREEN_ON.store(on, Ordering::Relaxed);
}

/// Whether the screen is on.
pub fn screen_on() -> bool {
    SCREEN_ON.load(Ordering::Relaxed)
}

/// The CPU clock of the T-Deck image, chosen at build time with `EM_TDECK_CPU_MHZ` (80, 160 or
/// 240; see [`crate::pure::tdeck_power::cpu_mhz`]). Every other image runs at the chip's
/// maximum.
pub const CPU_CLOCK: esp_hal::clock::CpuClock =
    match crate::pure::tdeck_power::cpu_mhz(option_env!("EM_TDECK_CPU_MHZ")) {
        80 => esp_hal::clock::CpuClock::_80MHz,
        160 => esp_hal::clock::CpuClock::_160MHz,
        _ => esp_hal::clock::CpuClock::_240MHz,
    };

/// Raised by the display task once the first frame (the boot splash) is lit, or once it gave up
/// on the panel.
static FIRST_FRAME: Signal<CriticalSectionRawMutex, ()> = Signal::new();

/// The longest the boot waits for the first frame (a panel that never answers must not hold the
/// node back long).
pub const FIRST_FRAME_WAIT_MS: u64 = 1500;

/// Says the first frame is up (or will never be): the boot goes on.
pub fn first_frame_done() {
    FIRST_FRAME.signal(());
}

/// Waits until the display task has lit the first frame, at most [`FIRST_FRAME_WAIT_MS`]. The
/// boot calls it before the role boots: the role's boot reads the flash in long stretches
/// without yielding, and a splash drawn meanwhile would come up strip by strip, slowly. On a
/// board without a display, and in the bench builds (which show their test picture for tens of
/// seconds first), it returns at once.
pub async fn first_frame() {
    if !DISPLAY_STARTED.load(Ordering::Relaxed)
        || cfg!(any(feature = "verbose-logs", feature = "ui-stress"))
    {
        return;
    }
    let t0 = Instant::now();
    if embassy_time::with_timeout(
        embassy_time::Duration::from_millis(FIRST_FRAME_WAIT_MS),
        FIRST_FRAME.wait(),
    )
    .await
    .is_err()
    {
        log::warn!("tdeck: no first frame after {FIRST_FRAME_WAIT_MS} ms; booting on");
    } else {
        info!(
            "tdeck: boot waited {} ms for the splash",
            t0.elapsed().as_millis()
        );
    }
}

/// [`start_display`] spawned the display task.
static DISPLAY_STARTED: AtomicBool = AtomicBool::new(false);

/// Puts the SD card into SPI mode the first time it is called, and does nothing after that.
/// Whoever uses the shared bus first calls it, after [`power_settled`]: the display task before
/// its panel init, the boot before the radio service starts. Both run on the thread executor,
/// and the first caller does it before it puts any other traffic on the bus, so the card never
/// sees the radio's or the display's traffic while still in SD mode.
pub fn wake_card_once() {
    if !CARD_WOKEN.swap(true, Ordering::Relaxed) {
        crate::chip::shared_spi::sd_wake();
    }
}

/// Hands the T-Deck hardware over (the board module's `take`).
pub fn provide_hw(hw: TdeckHw) {
    HW.lock(|c| *c.borrow_mut() = Some(hw));
}

/// Waits until the power rail has been up for [`POWER_SETTLE_MS`]. The rail comes up in the board
/// module's `take`, before the time driver starts, so the time since the driver's start is a
/// lower bound.
pub async fn power_settled() {
    Timer::at(Instant::from_millis(POWER_SETTLE_MS)).await;
}

/// Starts the display task, which shows the boot splash as early as it can (see the module
/// documentation). Call once the shared bus is set up (the radio's build) and before the role
/// boots; [`start`] follows with the rest. On a board that provided no hardware, logs and does
/// nothing.
pub fn start_display(spawner: Spawner) {
    let Some(hw) = HW.lock(|c| c.borrow_mut().take()) else {
        info!("tdeck: no display or input on this board");
        return;
    };
    let TdeckHw {
        power,
        backlight,
        touch_int,
        tft_cs,
        tft_dc,
        i2c,
        sda,
        scl,
        ball_up,
        ball_down,
        ball_left,
        ball_right,
        click,
    } = hw;
    // The rail stays driven for the whole run: its driver is kept here, never dropped.
    static KEEP: StaticCell<Output<'static>> = StaticCell::new();
    if KEEP.try_init(power).is_none() {
        // `start` runs once; a second call would have found no hardware above.
        error!("tdeck: started twice");
    }
    let display = ui_task::DisplayParts {
        cs: tft_cs,
        dc: tft_dc,
        backlight,
    };
    match ui_task::ui_task(display) {
        Ok(t) => {
            spawner.spawn(t);
            DISPLAY_STARTED.store(true, Ordering::Relaxed);
        }
        Err(e) => error!("cannot spawn the UI task: {e:?}"),
    }
    let inputs = input::InputParts {
        i2c,
        sda,
        scl,
        ball: [ball_up, ball_down, ball_left, ball_right],
        click,
        touch_int,
    };
    INPUT_HW.lock(|c| *c.borrow_mut() = Some(inputs));
}

/// Starts the input task, the storage task, the battery task, the sound task and the bus statistics. Call after [`power_settled`]
/// and [`wake_card_once`], with the radio service. Does nothing when [`start_display`] found no
/// hardware.
pub fn start(spawner: Spawner) {
    let Some(inputs) = INPUT_HW.lock(|c| c.borrow_mut().take()) else {
        return;
    };
    input::start(spawner, inputs);
    match crate::chip::shared_spi::bus_stats_task() {
        Ok(t) => spawner.spawn(t),
        Err(e) => error!("cannot spawn the bus stats task: {e:?}"),
    }
    match sd_task::sd_host(sd_task::sd_task_boxed()) {
        Ok(t) => spawner.spawn(t),
        Err(e) => error!("cannot spawn the storage task: {e:?}"),
    }
    match battery::battery_task() {
        Ok(t) => spawner.spawn(t),
        Err(e) => error!("cannot spawn the battery task: {e:?}"),
    }
    #[cfg(feature = "lua-apps")]
    sound::start(spawner);
    #[cfg(feature = "lua-bench")]
    if em_radio::TX_LOCKED {
        log::warn!("apps: BENCH IMAGE: this node never transmits");
    }
}
