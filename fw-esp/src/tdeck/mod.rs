//! The T-Deck's own hardware (feature `tdeck-ui`): the ST7789 display on the SPI2 it shares with
//! the radio ([`st7789`], `chip::shared_spi`) running the on-device UI ([`ui_task`]), the keyboard
//! and trackball ([`input`]), the touch panel ([`touch`]), and the bench builds' test picture with its redraw timings
//! ([`bench`]).
//!
//! The board module hands the pins over through [`provide_hw`] when it takes them, and [`start`]
//! takes them back once the boot has waited [`POWER_SETTLE_MS`] after the power rail came up. On a
//! board that handed nothing over (any other board in a `tdeck-ui` build) [`start`] does nothing.

pub mod bench;
pub mod input;
pub mod st7789;
pub mod touch;
pub mod ui_task;

use core::cell::RefCell;

use embassy_executor::Spawner;
use embassy_sync::blocking_mutex::Mutex;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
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

/// The hardware from the board module, until [`start`] takes it.
static HW: Mutex<CriticalSectionRawMutex, RefCell<Option<TdeckHw>>> =
    Mutex::new(RefCell::new(None));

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

/// Starts the UI on the display, the input task and the bus statistics. Call after [`power_settled`] and after the radio service has started. On a board
/// that provided no hardware, logs and does nothing.
pub fn start(spawner: Spawner) {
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
        Ok(t) => spawner.spawn(t),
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
    input::start(spawner, inputs);
    match crate::chip::shared_spi::bus_stats_task() {
        Ok(t) => spawner.spawn(t),
        Err(e) => error!("cannot spawn the bus stats task: {e:?}"),
    }
}
