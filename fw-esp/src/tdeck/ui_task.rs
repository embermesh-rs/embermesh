//! The T-Deck's UI loop: the em-ui `Ui` driven by the keyboard and trackball ([`INPUT`]), the
//! node bridge (`em_app::ui_bridge::UI_BRIDGE`) and its own deadlines, drawn on the ST7789 in DMA
//! strips.
//!
//! Each turn waits for whichever comes first: an input event, a change in the bridge, or the UI's
//! next deadline (toast end, minute clock, screen timeout). It then feeds the UI and draws the
//! dirty rectangles strip by strip: each strip is rendered into the DMA buffer first, with the bus
//! free, then sent ([`DisplaySpi::write_window`](crate::chip::shared_spi::DisplaySpi::write_window)
//! holds the bus only for the window commands and the DMA), and the task yields between strips. The backlight follows `Ui::screen_on`; with the screen off
//! nothing is drawn (the UI repaints everything when it wakes).
//!
//! The bench builds (`verbose-logs`, `ui-stress`) first show the test picture and log the redraw
//! timings ([`super::bench`]). With `ui-stress` (bench only, never in an image for use) the loop
//! redraws the whole screen without pause and walks through the screens on a fixed script, to
//! load the bus the display shares with the radio.

use em_app::ui_bridge::{UI_BRIDGE, UiHandle};
use em_ui::{Canvas, DirtyList, Rect, STRIP_PIXELS, StripPlan, Ui};
use embassy_time::Instant;
use esp_hal::dma::DmaTxBuf;
use esp_hal::gpio::{AnyPin, Output};
use log::{error, info};

use super::input::INPUT;
use super::st7789::St7789;
use crate::chip::shared_spi::{DisplaySpi, STRIP_BYTES, STRIP_PIXELS as BUS_STRIP_PIXELS, Window};

// The bus's strips are no larger than the ones em-ui plans for.
const _: () = assert!(BUS_STRIP_PIXELS <= STRIP_PIXELS);

/// The display's pins, from [`super::start`].
pub struct DisplayParts {
    /// Chip select (driven high since the board's start).
    pub cs: Output<'static>,
    /// Data/command.
    pub dc: AnyPin<'static>,
    /// Backlight (off).
    pub backlight: Output<'static>,
}

impl core::fmt::Debug for DisplayParts {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("DisplayParts").finish_non_exhaustive()
    }
}

/// The millisecond clock the UI runs on (wraps after 49 days, as the UI expects).
fn now_ms() -> u32 {
    Instant::now().as_millis() as u32
}

fn window(r: Rect) -> Window {
    Window {
        x: r.x,
        y: r.y,
        w: r.w,
        h: r.h,
    }
}

/// Renders the UI's view of `r` into `buf`.
fn render(ui: &Ui, r: Rect, buf: &mut DmaTxBuf) {
    let len = r.area() as usize * 2;
    if let Some(bytes) = buf.as_mut_slice().get_mut(..len) {
        ui.draw(&mut Canvas::new(r, bytes));
    }
}

/// Draws the rectangles of `dirty`, strip by strip: each is rendered with the bus free, then sent.
/// Returns the buffer and the number of strips that failed to send.
async fn paint(lcd: &mut St7789, ui: &Ui, mut buf: DmaTxBuf, dirty: &DirtyList) -> (DmaTxBuf, u32) {
    let mut failed = 0;
    for strip in StripPlan::new(dirty, BUS_STRIP_PIXELS) {
        render(ui, strip, &mut buf);
        let (sent, result) = lcd.write_window(window(strip), buf).await;
        buf = sent;
        if result.is_err() {
            failed += 1;
        }
        // The bus is free here: let the other tasks run between strips.
        embassy_futures::yield_now().await;
    }
    (buf, failed)
}

/// Brings the panel up and runs the UI. A panel that does not take its init is logged; the task
/// then ends with the backlight off, and the radio and BLE carry on.
#[embassy_executor::task]
pub async fn ui_task(parts: DisplayParts) {
    let DisplayParts {
        cs,
        dc,
        mut backlight,
    } = parts;
    let mut lcd = St7789::new(DisplaySpi::new(cs, dc));
    if let Err(e) = lcd.init().await {
        error!("display: init failed: {e:?}; no display");
        return;
    }
    let Ok(mut buf) = esp_hal::dma_tx_buffer!(STRIP_BYTES) else {
        error!("display: no DMA strip buffer; no display");
        return;
    };
    if cfg!(any(feature = "verbose-logs", feature = "ui-stress")) {
        backlight.set_high();
        buf = super::bench::run(&mut lcd, buf).await;
    }
    let mut node: UiHandle = UI_BRIDGE.handle();
    let mut ui = Ui::new();
    ui.sync(&mut node, now_ms());
    let _ = ui.take_dirty();
    let (strips, failed) = paint(&mut lcd, &ui, buf, &DirtyList::full()).await;
    backlight.set_high();
    info!("ui: started ({failed} strips failed)");

    #[cfg(feature = "ui-stress")]
    stress::run(&mut lcd, &mut ui, &mut node, strips, &mut backlight).await;
    #[cfg(not(feature = "ui-stress"))]
    normal::run(&mut lcd, &mut ui, &mut node, strips, &mut backlight).await;
}

/// The UI loop of the images for use: draws only what changed, and nothing with the screen off.
#[cfg(not(feature = "ui-stress"))]
mod normal {
    use embassy_futures::select::{Either3, select3};
    use embassy_time::Timer;

    use super::*;

    /// The longest wait without a deadline.
    const IDLE_MS: u32 = 60_000;

    pub(super) async fn run(
        lcd: &mut St7789,
        ui: &mut Ui,
        node: &mut UiHandle,
        mut strips: DmaTxBuf,
        backlight: &mut Output<'static>,
    ) -> ! {
        loop {
            // A deadline that passed while the last frame was drawn is due now (the wrapping
            // difference is then "negative").
            let wait_ms = ui.next_deadline().map_or(IDLE_MS, |d| {
                let left = d.wrapping_sub(now_ms());
                if (left as i32) <= 0 {
                    0
                } else {
                    left.min(IDLE_MS)
                }
            });
            match select3(
                INPUT.receive(),
                UI_BRIDGE.changed(),
                Timer::after_millis(u64::from(wait_ms)),
            )
            .await
            {
                Either3::First(ev) => ui.input(ev, node, now_ms()),
                Either3::Second(()) => ui.sync(node, now_ms()),
                Either3::Third(()) => ui.tick(node, now_ms()),
            }
            while let Ok(ev) = INPUT.try_receive() {
                ui.input(ev, node, now_ms());
            }
            let dirty = ui.take_dirty();
            if ui.screen_on() {
                // Paint first, then light: a screen that wakes shows the new picture, not the
                // one from before it went dark.
                if !dirty.is_empty() {
                    let (s, failed) = paint(lcd, ui, strips, &dirty).await;
                    strips = s;
                    if failed > 0 {
                        log::warn!("ui: {failed} strips failed to send");
                    }
                }
                backlight.set_high();
            } else {
                backlight.set_low();
            }
        }
    }
}

/// The `ui-stress` bench loop: full-screen redraws without pause, and a fixed walk through the
/// screens so each can be photographed under load.
#[cfg(feature = "ui-stress")]
mod stress {
    use em_ui::{InputEvent, Key};

    use super::*;

    /// The walk: how long to stay, then the event that moves on, and where that leads.
    const SCRIPT: [(u32, InputEvent, &str); 7] = [
        (10_000, InputEvent::Ball { dx: 1, dy: 0 }, "chats"),
        (6_000, InputEvent::Click, "chat view (first conversation)"),
        (8_000, InputEvent::Key(Key::Backspace), "chats"),
        (2_000, InputEvent::Ball { dx: 1, dy: 0 }, "contacts"),
        (10_000, InputEvent::Ball { dx: 1, dy: 0 }, "channels"),
        (10_000, InputEvent::Ball { dx: 1, dy: 0 }, "info"),
        (10_000, InputEvent::Ball { dx: 1, dy: 0 }, "home"),
    ];
    /// How often the frame rate is logged.
    const RATE_MS: u32 = 10_000;

    pub(super) async fn run(
        lcd: &mut St7789,
        ui: &mut Ui,
        node: &mut UiHandle,
        mut strips: DmaTxBuf,
        backlight: &mut Output<'static>,
    ) -> ! {
        info!("ui-stress: full redraws without pause; screen walk starts at home");
        let (mut step, mut step_at) = (0usize, now_ms());
        let (mut frames, mut failed, mut rate_at) = (0u32, 0u32, now_ms());
        loop {
            let now = now_ms();
            ui.sync(node, now);
            while let Ok(ev) = INPUT.try_receive() {
                ui.input(ev, node, now);
            }
            let (dwell, ev, next) = SCRIPT[step];
            if now.wrapping_sub(step_at) >= dwell {
                ui.input(ev, node, now);
                info!(
                    "ui-stress: step to {next}: tab {:?}, chat open {}, toast {}, screen on {}",
                    ui.tab(),
                    ui.open_conversation().is_some(),
                    ui.toast_open(),
                    ui.screen_on()
                );
                step = (step + 1) % SCRIPT.len();
                step_at = now;
            }
            ui.tick(node, now);
            let _ = ui.take_dirty();
            backlight.set_high();
            let (s, f) = paint(lcd, ui, strips, &DirtyList::full()).await;
            strips = s;
            frames += 1;
            failed += f;
            let since = now_ms().wrapping_sub(rate_at);
            if since >= RATE_MS {
                info!("ui-stress: {frames} full frames in {since} ms ({failed} strips failed)");
                frames = 0;
                failed = 0;
                rate_at = now_ms();
            }
        }
    }
}
