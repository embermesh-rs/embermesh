//! The T-Deck's UI loop: the em-ui `Ui` driven by the keyboard and trackball ([`INPUT`]), the
//! node bridge (`em_app::ui_bridge::UI_BRIDGE`) and its own deadlines, drawn on the ST7789 in DMA
//! strips.
//!
//! The task starts while the node still boots ([`super::start_display`]): it brings the panel up,
//! draws the first frame (the COARSE UI's boot splash) and only then turns the backlight on, so
//! no uninitialised panel memory is ever lit. The splash's timer starts at that first frame
//! ([`Ui::tick`], which reads nothing from the node). The bridge is read ([`Ui::sync`]) only once
//! the mesh loop's first exchange has built the node status ([`UiBridge::is_ready`]): the
//! firmware version then appears on the splash.
//!
//! Each turn waits for whichever comes first: an input event, a change in the bridge, or the UI's
//! next deadline (splash end, toast end, minute clock, screen timeout). It then feeds the UI and draws the
//! dirty rectangles strip by strip: each strip is rendered into the DMA buffer first, with the bus
//! free, then sent ([`DisplaySpi::write_window`](crate::chip::shared_spi::DisplaySpi::write_window)
//! holds the bus only for the window commands and the DMA), and the task yields between strips. The backlight follows `Ui::screen_on`; with the screen off
//! nothing is drawn (the UI repaints everything when it wakes).
//!
//! When the screen times out the panel goes fully off, not only its backlight: backlight off,
//! then DISPOFF and SLPIN ([`St7789::sleep`]). On wake: SLPOUT ([`St7789::wake`]), the whole
//! screen drawn into the panel's memory, DISPON, and only then the backlight, so the old picture
//! never shows.
//!
//! The backlight runs at the brightness setting ([`UiBridge::backlight_pct`]: the saved value,
//! or the preview while its editor is open) through the pulse dimmer ([`Backlight`]); it is set
//! again on every turn, which sends pulses only when the level changed.
//!
//! When the backup passphrase page closes, the strip buffer is wiped: its last strip may still
//! hold the words' pixels. Input times go to [`super::note_input`] (the storage task writes its
//! journal when the UI is idle).
//!
//! The bench builds (`verbose-logs`, `ui-stress`) first show the test picture and log the redraw
//! timings ([`super::bench`]). With `ui-stress` (bench only, never in an image for use) the loop
//! redraws the whole screen without pause and walks through the screens on a fixed script, to
//! load the bus the display shares with the radio. A `ui-stress` image built with the
//! environment variable `EM_UI_STRESS_SETTINGS` set first walks once through the settings
//! editors and CHANGES the node's settings: the name (and back), the radio preset (to "USA",
//! saved for the next boot, so the node does not transmit until its radio is set back and it
//! restarts) and the TX power (+1 dB). Set the radio and power back over the console afterwards.

extern crate alloc;

use alloc::boxed::Box;
#[cfg(not(feature = "handheld-ota"))]
use em_app::ui_bridge::UiHandle;
use em_app::ui_bridge::{UI_BRIDGE, UiBridge};
use em_ui::{Canvas, DirtyList, Rect, STRIP_PIXELS, StripPlan, Ui};
use embassy_time::Instant;
use esp_hal::dma::DmaTxBuf;
use esp_hal::gpio::{AnyPin, Output};
use log::{error, info};

use super::backlight::Backlight;
use super::input::INPUT;
use super::st7789::St7789;
use crate::chip::shared_spi::{DisplaySpi, STRIP_BYTES, STRIP_PIXELS as BUS_STRIP_PIXELS, Window};

/// The node the UI drives: the role's UI bridge, with the update controller's flow on the
/// handheld build.
#[cfg(feature = "handheld-ota")]
pub(super) type Node =
    em_ui::update_node::WithUpdate<em_app::ui_bridge::UiHandle, super::update::TdeckUpdate>;
/// The node the UI drives: the role's UI bridge.
#[cfg(not(feature = "handheld-ota"))]
pub(super) type Node = UiHandle;

/// The update flow wants a read every second (see `TdeckUpdate::wants_poll`).
#[cfg(all(feature = "handheld-ota", not(feature = "ui-stress")))]
pub(super) fn update_poll(ui: &Ui, node: &Node) -> bool {
    ui.fw_sheet_open() || node.port.wants_poll()
}

/// No update flow without `handheld-ota`.
#[cfg(not(any(feature = "handheld-ota", feature = "ui-stress")))]
pub(super) fn update_poll(_ui: &Ui, _node: &Node) -> bool {
    false
}

/// The longest wait while the update flow wants reading, ms.
#[cfg(not(feature = "ui-stress"))]
const UPDATE_POLL_MS: u32 = 1_000;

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
pub(super) fn now_ms() -> u32 {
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

/// How the strips of a frame are paced.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Pace {
    /// Yield to the other tasks between strips (normal drawing).
    Yield,
    /// No yield between strips: the whole frame goes out in one run (about 70 ms for the full
    /// screen). Only for the first frame after the boot splash, so Home replaces the splash in
    /// one sweep even while the boot's background work (the card's free-space count, paced while
    /// the display draws) runs. The bus is still taken per strip, so the radio (on its own
    /// interrupt executor) is not held off.
    Burst,
}

/// Draws the rectangles of `dirty`, strip by strip: each is rendered with the bus free, then sent.
/// Returns the buffer and the number of strips that failed to send.
pub(super) async fn paint(
    lcd: &mut St7789,
    ui: &Ui,
    mut buf: DmaTxBuf,
    dirty: &DirtyList,
    pace: Pace,
) -> (DmaTxBuf, u32) {
    let mut failed = 0;
    for strip in StripPlan::new(dirty, BUS_STRIP_PIXELS) {
        render(ui, strip, &mut buf);
        let (sent, result) = lcd.write_window(window(strip), buf).await;
        buf = sent;
        if result.is_err() {
            failed += 1;
        }
        // The bus is free here: let the other tasks run between strips.
        if pace == Pace::Yield {
            embassy_futures::yield_now().await;
        }
    }
    if pace == Pace::Burst {
        embassy_futures::yield_now().await;
    }
    (buf, failed)
}

/// Reads the node into the UI once the bridge is ready; before that only runs the UI's timers
/// (the splash must not show the empty node the bridge reports until its first exchange).
pub(super) fn sync_or_tick(ui: &mut Ui, node: &mut Node, bridge: &UiBridge, now: u32) {
    if bridge.is_ready() {
        ui.sync(node, now);
    } else {
        ui.tick(node, now);
    }
}

/// Brings the panel up and runs the UI. A panel that does not take its init is logged; the task
/// then ends with the backlight off, and the radio and BLE carry on.
#[embassy_executor::task]
pub async fn ui_task(parts: DisplayParts) {
    let DisplayParts { cs, dc, backlight } = parts;
    // The update controller's capability (`crate::handheld::ota`): taken here, so the UI task
    // is the only holder for the run; the update flow it hands to the UI keeps it.
    #[cfg(feature = "handheld-ota")]
    let ota_cap = super::ota_cap::UiCap::take();
    let mut backlight = Backlight::new(backlight);
    // The panel and the card share the rail and the bus: wait for the rail, and put the card
    // into SPI mode before the panel's first command.
    super::power_settled().await;
    super::wake_card_once();
    let mut lcd = St7789::new(DisplaySpi::new(cs, dc));
    if let Err(e) = lcd.init().await {
        error!("display: init failed: {e:?}; no display");
        super::first_frame_done();
        return;
    }
    let Ok(mut buf) = esp_hal::dma_tx_buffer!(STRIP_BYTES) else {
        error!("display: no DMA strip buffer; no display");
        super::first_frame_done();
        return;
    };
    if cfg!(any(feature = "verbose-logs", feature = "ui-stress")) {
        backlight.set_pct(100);
        buf = super::bench::run(&mut lcd, buf).await;
    }
    #[cfg(feature = "handheld-ota")]
    let mut node: Node = em_ui::update_node::WithUpdate {
        node: UI_BRIDGE.handle(),
        port: super::update::TdeckUpdate::new(ota_cap),
    };
    #[cfg(not(feature = "handheld-ota"))]
    let mut node: Node = UI_BRIDGE.handle();
    // A new UI shows the splash; it needs no node data to draw. On the heap, whose first region is the
    // PSRAM: in this task's future its 2.7 KiB would be internal memory. Only this task uses it.
    let mut ui = Box::new(Ui::new());
    let _ = ui.take_dirty();
    let (strips, failed) = paint(&mut lcd, &ui, buf, &DirtyList::full(), Pace::Yield).await;
    // Light only a drawn picture (at full brightness until the settings were read).
    backlight.set_pct(UI_BRIDGE.backlight_pct());
    // The splash's timer starts now that it can be seen. `tick` reads nothing from the node.
    ui.tick(&mut node, now_ms());
    let _ = ui.take_dirty();
    super::first_frame_done();
    info!(
        "ui: splash at {} ms after boot ({failed} strips failed)",
        Instant::now().as_millis()
    );

    #[cfg(feature = "ui-stress")]
    stress::run(&mut lcd, &mut ui, &mut node, strips, &mut backlight).await;
    #[cfg(not(feature = "ui-stress"))]
    normal::run(&mut lcd, &mut ui, &mut node, strips, &mut backlight).await;
}

/// The UI loop of the images for use: draws only what changed, and nothing with the screen off.
#[cfg(not(feature = "ui-stress"))]
mod normal {
    #[cfg(feature = "lua-apps")]
    use embassy_futures::select::select;
    use embassy_futures::select::{Either3, select3};
    use embassy_time::Timer;

    #[cfg(feature = "lua-apps")]
    use super::super::app_screen;
    use super::*;
    #[cfg(feature = "lua-apps")]
    use crate::pure::app_view::{RETRY_MS, Retry, Turned, UiPanel};
    use crate::pure::tdeck_power::is_dark_touch;

    /// The longest wait without a deadline.
    const IDLE_MS: u32 = 60_000;
    /// How often the UI task looks after the app in the background, at the least, ms: whether it has to end
    /// does not always wake this task.
    #[cfg(feature = "lua-apps")]
    const LOOK_MS: u32 = 1_000;
    /// Bench builds log every frame time until this long after the boot.
    #[cfg(feature = "verbose-logs")]
    const FRAME_LOG_UNTIL_MS: u64 = 60_000;
    /// Bench builds log a frame slower than this at any time, ms.
    #[cfg(feature = "verbose-logs")]
    const SLOW_FRAME_MS: u64 = 150;

    /// Bench builds only (`verbose-logs`, built with the environment variable
    /// `EM_UI_SLEEP_PROBE` set): this long after the panel went to sleep a synthetic key wakes
    /// it, so the panel's sleep and wake can be watched on the bench without a hand on the
    /// keyboard. `None` in every other build.
    const SLEEP_PROBE_MS: Option<u32> =
        if cfg!(feature = "verbose-logs") && option_env!("EM_UI_SLEEP_PROBE").is_some() {
            Some(15_000)
        } else {
            None
        };

    /// Hands one input event to the UI, except a touch from before the screen went dark.
    fn take_input(ui: &mut Ui, node: &mut Node, ev: em_ui::InputEvent) {
        if is_dark_touch(&ev, ui.screen_on()) {
            return;
        }
        super::super::note_input();
        #[cfg(feature = "lua-bench")]
        let (ignored, key) = (ui.ignored_after_app(), ev);
        ui.input(ev, node, now_ms());
        #[cfg(feature = "lua-bench")]
        if ui.ignored_after_app() == ignored {
            super::super::app_bench::to_ui(&key);
        } else {
            super::super::app_bench::dropped([key]);
        }
    }

    pub(super) async fn run(
        lcd: &mut St7789,
        ui: &mut Ui,
        node: &mut Node,
        mut strips: DmaTxBuf,
        backlight: &mut Backlight,
    ) -> ! {
        let mut pass_open = false;
        // The splash was up at the last frame (the first Home frame goes out in one burst).
        let mut splash_was_open = ui.splash_open();
        // When the panel last went to sleep (for the bench's sleep probe).
        let mut slept_at: Option<u32> = None;
        #[cfg(feature = "settings-probe")]
        let mut settings_probe = super::probe::Probe::new();
        #[cfg(feature = "lua-apps")]
        let mut panel = UiPanel::default();
        // The app that the user has left.
        #[cfg(feature = "lua-apps")]
        let mut kept = None;
        // The update bench's `ui shot`: the picture it holds and sends.
        #[cfg(feature = "ota-bench")]
        let mut shot = super::super::ota_shot::ShotTask::new();
        loop {
            // An app has the screen until it is closed. Then the UI is painted before anything else:
            // nobody may act on a picture that is not the UI's any more.
            #[cfg(feature = "lua-apps")]
            let (ended, turned);
            #[cfg(feature = "lua-apps")]
            {
                #[cfg(feature = "lua-bench")]
                super::super::app_bench::turn().await;
                ended = match app_screen::look_after(&mut kept, ui, node) {
                    Some(end) => {
                        end.await;
                        true
                    }
                    None => false,
                };
                let light = &mut panel.light;
                match app_screen::turn(&mut kept, lcd, ui, node, strips, backlight, light) {
                    Ok(app) => (strips, turned, kept) = app.await,
                    Err(s) => (strips, turned) = (s, Turned::Nothing),
                }
            }
            #[cfg(feature = "lua-apps")]
            let repaint = ended || turned.repaint();
            #[cfg(not(feature = "lua-apps"))]
            let repaint = false;
            // The update bench: the console's WiFi save, and what the UI shows for `ui state`.
            #[cfg(feature = "ota-bench")]
            super::super::ota_bench::ui_turn(ui, node);
            // A picture of what the UI draws: read-only, so before the turn's own changes.
            #[cfg(feature = "ota-bench")]
            shot.turn(ui).await;
            #[cfg(feature = "settings-probe")]
            if super::probe::ON && UI_BRIDGE.is_ready() && settings_probe.poll(node, now_ms()) {
                // Keep the screen lit for the bench's photos of the brightness steps.
                ui.input(
                    em_ui::InputEvent::Key(em_ui::Key::Other(0x01)),
                    node,
                    now_ms(),
                );
            }
            let mut probed = false;
            if let (Some(probe), Some(at)) = (SLEEP_PROBE_MS, slept_at)
                && now_ms().wrapping_sub(at) >= probe
            {
                info!("ui: sleep probe: a synthetic key wakes the screen");
                slept_at = None;
                probed = true;
                ui.input(
                    em_ui::InputEvent::Key(em_ui::Key::Other(0x01)),
                    node,
                    now_ms(),
                );
            }
            // A deadline that passed while the last frame was drawn is due now (the wrapping
            // difference is then "negative").
            let probe_left = SLEEP_PROBE_MS
                .zip(slept_at)
                .map(|(p, at)| p.saturating_sub(now_ms().wrapping_sub(at)));
            let wait_ms = ui
                .next_deadline()
                .map_or(IDLE_MS, |d| {
                    let left = d.wrapping_sub(now_ms());
                    if (left as i32) <= 0 {
                        0
                    } else {
                        left.min(IDLE_MS)
                    }
                })
                .min(probe_left.unwrap_or(IDLE_MS));
            // The probe key is drawn at once, as a real key is.
            let wait_ms = if probed { 0 } else { wait_ms };
            // The update flow changes without the bridge noticing (an upload on the network
            // thread, the WiFi joining): read it every second while it may.
            let polling = update_poll(ui, node);
            let wait_ms = if polling {
                wait_ms.min(UPDATE_POLL_MS)
            } else {
                wait_ms
            };
            // The update bench takes the console's requests within half a second, and writes the
            // lines of a picture in steps while some are due.
            #[cfg(feature = "ota-bench")]
            let wait_ms = wait_ms.min(if shot.sending() {
                super::super::ota_shot::PUMP_MS
            } else {
                super::super::ota_bench::TURN_MS
            });
            // The settings probe steps on a one-second tick.
            #[cfg(feature = "settings-probe")]
            let wait_ms = if super::probe::ON {
                wait_ms.min(1000)
            } else {
                wait_ms
            };
            // What failed is tried again: to wake the panel, to light it, to paint.
            #[cfg(feature = "lua-apps")]
            let wait_ms = if !ui.screen_on() {
                wait_ms
            } else if lcd.is_asleep() {
                wait_ms.min(RETRY_MS)
            } else {
                panel.left(now_ms()).map_or(wait_ms, |ms| wait_ms.min(ms))
            };
            #[cfg(feature = "lua-apps")]
            let wait_ms = wait_ms.min(node.port.apps.wait_ms().unwrap_or(IDLE_MS));
            #[cfg(feature = "lua-apps")]
            let wait_ms = if kept.is_some() {
                wait_ms.min(LOOK_MS)
            } else {
                wait_ms
            };
            // What the trackball and the keys do goes by this.
            #[cfg(feature = "lua-apps")]
            super::super::apps::see(ui.app_sight());
            let timer = Timer::after_millis(u64::from(wait_ms));
            #[cfg(feature = "lua-apps")]
            let timer = select(
                timer,
                select(super::super::apps::wake(), super::super::app_shelf::wake()),
            );
            if !repaint {
                match select3(INPUT.receive(), UI_BRIDGE.changed(), timer).await {
                    Either3::First(ev) => take_input(ui, node, ev),
                    Either3::Second(()) => {
                        // The state of the card comes this way.
                        #[cfg(feature = "lua-apps")]
                        node.port.apps.poll();
                        sync_or_tick(ui, node, &UI_BRIDGE, now_ms());
                        #[cfg(feature = "lua-apps")]
                        if kept.is_some() {
                            app_screen::tell_news(node);
                        }
                    }
                    Either3::Third(_) => {
                        // The UI reads the apps on the card in every turn.
                        #[cfg(feature = "lua-apps")]
                        node.port.apps.poll();
                        ui.tick(node, now_ms());
                        // The bridge does not say that the volume of apps was saved or is grey now.
                        #[cfg(feature = "lua-apps")]
                        let polling = polling || super::super::app_volume::has_news();
                        // Reads the update view (and so runs the controller's timeout).
                        if polling {
                            sync_or_tick(ui, node, &UI_BRIDGE, now_ms());
                        }
                    }
                }
                while let Ok(ev) = INPUT.try_receive() {
                    take_input(ui, node, ev);
                }
            }
            let dirty = ui.take_dirty();
            #[cfg(feature = "lua-apps")]
            let dirty = if panel.paint_due(now_ms()) {
                DirtyList::full()
            } else {
                dirty
            };
            if ui.screen_on() {
                // Paint first, then light: a screen that wakes shows the new picture, not the
                // one from before it went dark.
                let waking = lcd.is_asleep();
                if waking && let Err(e) = lcd.wake().await {
                    log::warn!("ui: panel did not leave sleep: {e:?}");
                }
                if !dirty.is_empty() {
                    let pace = if splash_was_open && !ui.splash_open() {
                        Pace::Burst
                    } else {
                        Pace::Yield
                    };
                    let t0 = Instant::now();
                    let (s, failed) = paint(lcd, ui, strips, &dirty, pace).await;
                    strips = s;
                    if failed > 0 {
                        log::warn!("ui: {failed} strips failed to send");
                    }
                    #[cfg(feature = "lua-apps")]
                    {
                        let whole = dirty.pixels() == Rect::SCREEN.area();
                        panel.painted(whole, failed == 0, now_ms());
                    }
                    // Bench builds: the frame times, all of them in the first minute after the
                    // boot (the card's free-space count runs then) and the slow ones after it.
                    #[cfg(feature = "verbose-logs")]
                    {
                        let ms = t0.elapsed().as_millis();
                        if Instant::now().as_millis() < FRAME_LOG_UNTIL_MS || ms >= SLOW_FRAME_MS {
                            info!(
                                "ui: frame of {} px in {ms} ms",
                                dirty.rects().iter().map(Rect::area).sum::<u32>()
                            );
                        }
                    }
                    #[cfg(not(feature = "verbose-logs"))]
                    let _ = t0;
                }
                if waking {
                    match lcd.display_on().await {
                        Ok(()) => info!("ui: panel on (SLPOUT, full frame, DISPON)"),
                        Err(e) => {
                            log::warn!("ui: panel did not turn on: {e:?}");
                            #[cfg(feature = "lua-apps")]
                            panel.light.tried(false, now_ms());
                        }
                    }
                }
                #[cfg(feature = "lua-apps")]
                if panel.light.due(now_ms()) {
                    let lit = lcd.display_on().await;
                    panel.light.tried(lit.is_ok(), now_ms());
                    info!("ui: panel on: {lit:?}");
                }
                backlight.set_pct(UI_BRIDGE.backlight_pct());
            } else {
                // Before the panel's sleep, which waits: the input task then stops reading touches
                // for a screen that is dark already.
                super::super::set_screen_on(false);
                backlight.off();
                #[cfg(feature = "lua-apps")]
                {
                    panel.light = Retry::default();
                }
                // Fully off: the panel's own drivers too, not only the backlight.
                if !lcd.is_asleep() {
                    match lcd.sleep().await {
                        Ok(()) => {
                            info!("ui: panel off (DISPOFF, SLPIN)");
                            slept_at = Some(now_ms());
                        }
                        Err(e) => log::warn!("ui: panel did not go to sleep: {e:?}"),
                    }
                }
            }
            // The input task follows the screen (touch sleep, slower polls, keyboard light); a
            // screen that comes on counts once it is drawn.
            super::super::set_screen_on(ui.screen_on());
            // The passphrase page just closed (and the screen behind it was drawn, if on): no
            // passphrase pixels may stay in the strip buffer.
            let open = ui.passphrase_open();
            if pass_open && !open {
                wipe(&mut strips);
            }
            pass_open = open;
            if ui.screen_on() {
                splash_was_open = ui.splash_open();
            }
            #[cfg(feature = "lua-apps")]
            {
                // Pressed before the UI could be seen again: meant for the app.
                if turned.discard() {
                    app_screen::discard_input();
                }
                if ui.screen_on() && !lcd.is_asleep() && panel.seen() {
                    ui.seen_after_app(now_ms());
                }
            }
        }
    }
}

/// Bench builds only (feature `settings-probe`, `cargo xtask build lilygo-tdeck companion
/// --settings-probe`, and the build-time variable `EM_UI_SETTINGS_PROBE` set): a fixed walk through the generic settings API, for the bench
/// to watch the backlight and read the values back over the CLI and the companion protocol.
/// It CHANGES the node's settings: the brightness and the screen timeout are put back at the
/// end (as the explicit values they read as, 100 % and 60 s when unset); the airtime factor,
/// flood retries, time zone, telemetry base mode and auto-add hop limit stay changed for the
/// bench to read back and set back over the CLI and the companion protocol. Each step and result
/// is logged. Never in an image for use.
#[cfg(all(feature = "settings-probe", not(feature = "ui-stress")))]
mod probe {
    use em_ui::model::{SettingId, SettingValue, UiNode};
    use log::info;

    use super::now_ms;

    /// Built with the probe.
    pub(super) const ON: bool = option_env!("EM_UI_SETTINGS_PROBE").is_some() || RESET_ONLY;
    /// Built with `EM_UI_SETTINGS_PROBE_RESET` set instead: only set the brightness and the
    /// screen timeout to their defaults (100 %, 60 s), for a bench node left otherwise.
    const RESET_ONLY: bool = option_env!("EM_UI_SETTINGS_PROBE_RESET").is_some();

    /// The `reset-display` walk.
    const RESET_STEPS: [(u32, Do); 4] = [
        (
            20_000,
            Do::Set(SettingId::Brightness, SettingValue::Int(100)),
        ),
        (
            2_000,
            Do::Set(SettingId::ScreenTimeout, SettingValue::Int(60)),
        ),
        (2_000, Do::Mark("done")),
        (u32::MAX, Do::Mark("never")),
    ];

    /// What a step does.
    enum Do {
        /// Remember the values of [`TOUCHED`].
        Save,
        /// Set a value (logged with its result).
        Set(SettingId, SettingValue),
        /// Expect the check to refuse this value (logged).
        Refuse(SettingId, SettingValue),
        /// Log a marker for the bench.
        Mark(&'static str),
        /// Put back the remembered values.
        Restore,
    }

    /// The settings the probe puts back.
    const TOUCHED: [SettingId; 2] = [SettingId::Brightness, SettingId::ScreenTimeout];
    /// The settings the probe leaves changed (their first values are logged).
    const LEFT_CHANGED: [SettingId; 5] = [
        SettingId::AirtimeFactor,
        SettingId::FloodRetries,
        SettingId::TimeZone,
        SettingId::TelemetryBase,
        SettingId::AutoAddMaxHops,
    ];

    /// The walk: how long to wait before each step (ms), then the step.
    const STEPS: [(u32, Do); 22] = [
        (20_000, Do::Save),
        (1_000, Do::Set(SettingId::Brightness, SettingValue::Int(10))),
        (
            30_000,
            Do::Set(SettingId::Brightness, SettingValue::Int(50)),
        ),
        (
            30_000,
            Do::Set(SettingId::Brightness, SettingValue::Int(100)),
        ),
        (
            30_000,
            Do::Set(SettingId::Brightness, SettingValue::Int(30)),
        ),
        (3_000, Do::Set(SettingId::Brightness, SettingValue::Int(80))),
        (
            3_000,
            Do::Set(SettingId::Brightness, SettingValue::Int(100)),
        ),
        (
            3_000,
            Do::Set(SettingId::AirtimeFactor, SettingValue::Int(5)),
        ),
        (
            2_000,
            Do::Set(SettingId::FloodRetries, SettingValue::Int(2)),
        ),
        (2_000, Do::Set(SettingId::TimeZone, SettingValue::Int(330))),
        (
            2_000,
            Do::Set(SettingId::TelemetryBase, SettingValue::Int(1)),
        ),
        (
            2_000,
            Do::Set(SettingId::AutoAddMaxHops, SettingValue::Int(7)),
        ),
        (
            2_000,
            Do::Refuse(SettingId::Brightness, SettingValue::Int(5)),
        ),
        (
            1_000,
            Do::Refuse(SettingId::ScreenTimeout, SettingValue::Int(301)),
        ),
        (
            1_000,
            Do::Refuse(SettingId::TelemetryBase, SettingValue::Int(3)),
        ),
        (1_000, Do::Set(SettingId::CadOffset, SettingValue::Int(99))),
        (
            2_000,
            Do::Set(SettingId::ScreenTimeout, SettingValue::Int(15)),
        ),
        (2_000, Do::Mark("readback window open (90 s)")),
        (90_000, Do::Mark("readback window closed")),
        (1_000, Do::Restore),
        (5_000, Do::Mark("done")),
        (u32::MAX, Do::Mark("never")),
    ];

    /// Where the walk is.
    pub(super) struct Probe {
        step: usize,
        at: Option<u32>,
        saved: heapless::Vec<(SettingId, SettingValue), 8>,
        /// The setting the last step changed: read back and logged before the next step (the
        /// UI takes the change's result itself).
        last: Option<SettingId>,
    }

    impl Probe {
        pub(super) fn new() -> Self {
            Probe {
                step: 0,
                at: None,
                saved: heapless::Vec::new(),
                last: None,
            }
        }

        /// Logs a result that came, then runs the next step when due.
        /// Returns true when a brightness step ran (the caller wakes the screen for it).
        pub(super) fn poll(&mut self, node: &mut dyn UiNode, now: u32) -> bool {
            let at = *self.at.get_or_insert(now);
            let steps: &[(u32, Do)] = if RESET_ONLY { &RESET_STEPS } else { &STEPS };
            let Some((wait, what)) = steps.get(self.step) else {
                return false;
            };
            if now.wrapping_sub(at) < *wait {
                return false;
            }
            if let Some(id) = self.last.take()
                && let Some(s) = node.setting(id)
            {
                info!(
                    "settings probe: now {id:?} = {:?} (pending {:?})",
                    s.value, s.pending
                );
            }
            let wake = matches!(what, Do::Set(SettingId::Brightness, _));
            match what {
                Do::Save => {
                    self.saved.clear();
                    for id in TOUCHED {
                        if let Some(s) = node.setting(id) {
                            let _ = self.saved.push((id, s.value));
                        }
                    }
                    info!("settings probe: saved {} values", self.saved.len());
                    // The ones left changed, for the bench to set back.
                    for id in LEFT_CHANGED {
                        if let Some(s) = node.setting(id) {
                            info!("settings probe: before {id:?} = {:?}", s.value);
                        }
                    }
                }
                Do::Set(id, v) => {
                    let r = node.setting_set(*id, v);
                    info!("settings probe: set {id:?} = {v:?}: queued {r:?}");
                    self.last = Some(*id);
                }
                Do::Refuse(id, v) => {
                    let r = node.setting_check(*id, v);
                    info!("settings probe: check {id:?} = {v:?}: {r:?}");
                }
                Do::Mark(m) => info!("settings probe: {m}"),
                Do::Restore => {
                    if let Some((id, v)) = self.saved.pop() {
                        let r = node.setting_set(id, &v);
                        info!("settings probe: restore {id:?} = {v:?}: queued {r:?}");
                        self.last = Some(id);
                        // Stay on this step until the list is empty.
                        self.at = Some(now_ms());
                        return false;
                    }
                    info!("settings probe: restored");
                }
            }
            self.step += 1;
            self.at = Some(now);
            wake
        }
    }
}

/// Overwrites the whole strip buffer with zeros.
fn wipe(buf: &mut DmaTxBuf) {
    let b = buf.as_mut_slice();
    b.fill(0);
    // The DMA buffer is not read again before the next render: keep the stores.
    core::hint::black_box(b);
}

/// The `ui-stress` bench loop: full-screen redraws without pause, and a fixed walk through the
/// screens so each can be photographed under load.
#[cfg(feature = "ui-stress")]
mod stress {
    use em_ui::{InputEvent, Key};

    use super::*;

    const LEFT: InputEvent = InputEvent::Ball { dx: -1, dy: 0 };
    const RIGHT: InputEvent = InputEvent::Ball { dx: 1, dy: 0 };
    const DOWN: InputEvent = InputEvent::Ball { dx: 0, dy: 1 };
    const UP: InputEvent = InputEvent::Ball { dx: 0, dy: -1 };
    const ENTER: InputEvent = InputEvent::Key(Key::Enter);
    const BKSP: InputEvent = InputEvent::Key(Key::Backspace);

    /// Set at build time: walk the settings editors once first (see the module documentation).
    const SETTINGS_WALK: bool = option_env!("EM_UI_STRESS_SETTINGS").is_some();

    /// The settings walk, in the same form as [`SCRIPT`]. It answers the confirmation sheets
    /// (unlike the main walk) and leaves the radio preset and the TX power changed.
    const SETTINGS: [(u32, InputEvent, &str); 36] = [
        (4_000, key(b'e'), "settings"),
        (2_000, ENTER, "settings: device"),
        (3_000, ENTER, "device: name editor"),
        (2_000, key(b'-'), "name: typed -"),
        (500, key(b'U'), "name: typed U"),
        (500, key(b'I'), "name: typed I"),
        (8_000, ENTER, "name: confirmation sheet"),
        (8_000, ENTER, "name: saved"),
        (8_000, ENTER, "device: name editor again"),
        (1_000, BKSP, "name: erased 1"),
        (500, BKSP, "name: erased 2"),
        (500, BKSP, "name: erased 3"),
        (2_000, ENTER, "name: confirmation sheet (old name)"),
        (3_000, ENTER, "name: saved back"),
        (5_000, LEFT, "settings"),
        (1_000, DOWN, "settings: radio selected"),
        (1_000, ENTER, "settings: radio"),
        (6_000, ENTER, "radio: preset list"),
        (3_000, key(b'u'), "preset list: USA"),
        (8_000, ENTER, "preset: confirmation sheet (on Cancel)"),
        (6_000, UP, "preset: Change radio highlighted"),
        (2_000, ENTER, "preset: saved, restart question"),
        (8_000, DOWN, "restart question: Later highlighted"),
        (1_000, ENTER, "radio page: restart pending"),
        (8_000, DOWN, "radio page: TX power"),
        (1_000, ENTER, "TX power editor"),
        (2_000, UP, "TX power +1"),
        (6_000, ENTER, "TX power: confirmation sheet (on Cancel)"),
        (3_000, UP, "TX power: Save highlighted"),
        (1_000, ENTER, "TX power: saved, restart question"),
        (6_000, DOWN, "restart question: Later highlighted"),
        (1_000, ENTER, "radio page"),
        (6_000, LEFT, "settings"),
        (1_000, LEFT, "home"),
        (1_000, key(b'c'), "chats"),
        (1_000, LEFT, "home: the settings walk is done"),
    ];
    const fn key(b: u8) -> InputEvent {
        InputEvent::Key(Key::Char(b))
    }

    /// The walk through the COARSE UI: how long to stay, then the event that moves on, and
    /// where that leads. It opens every tile by its hotkey (C O A R S E) from Home and goes back
    /// with the trackball, switches the list pills, opens a chat, the packet log and every
    /// Settings page but Storage (the Storage section is opened from its tile), moves into the
    /// traffic strip and starts and cancels a quick reply there. It never sends Enter or a click
    /// where it could send or confirm anything, and it never reveals the PIN. Where a list is
    /// empty a step does nothing, and the log shows where the walk really is.
    const SCRIPT: [(u32, InputEvent, &str); 39] = [
        (8_000, key(b'c'), "chats"),
        (5_000, key(b'.'), "chats: channels"),
        (5_000, key(b','), "chats: conversations"),
        (3_000, InputEvent::Click, "chat view (first conversation)"),
        (6_000, InputEvent::Key(Key::Backspace), "chats"),
        (2_000, LEFT, "home"),
        (3_000, key(b'o'), "contacts"),
        (5_000, key(b'.'), "contacts: next kind"),
        (5_000, key(b','), "contacts: all"),
        (3_000, LEFT, "home"),
        (3_000, key(b'a'), "apps"),
        (5_000, LEFT, "home"),
        (3_000, key(b'r'), "radio"),
        (5_000, key(b'p'), "radio: packet log"),
        (8_000, DOWN, "radio: packet log, scrolled"),
        (4_000, LEFT, "radio"),
        (2_000, LEFT, "home"),
        (3_000, key(b's'), "storage"),
        (8_000, LEFT, "home"),
        (3_000, key(b'e'), "settings"),
        (3_000, RIGHT, "settings: device"),
        (5_000, LEFT, "settings"),
        (1_000, DOWN, "settings: radio selected"),
        (1_000, RIGHT, "settings: radio"),
        (5_000, LEFT, "settings"),
        (1_000, DOWN, "settings: bluetooth selected"),
        (1_000, RIGHT, "settings: bluetooth (PIN hidden)"),
        (5_000, LEFT, "settings"),
        (1_000, DOWN, "settings: storage selected"),
        (1_000, DOWN, "settings: keys selected"),
        (1_000, RIGHT, "settings: keys"),
        (5_000, LEFT, "settings"),
        (2_000, LEFT, "home (settings tile)"),
        (3_000, DOWN, "strip: newest"),
        (3_000, DOWN, "strip: second"),
        (3_000, key(b'h'), "strip: quick reply"),
        (
            4_000,
            InputEvent::Key(Key::Backspace),
            "strip: quick reply erased",
        ),
        (
            2_000,
            InputEvent::Key(Key::Backspace),
            "strip (quick reply cancelled)",
        ),
        // Back on the tiles, so the next round's hotkeys open sections, not a quick reply.
        (2_000, InputEvent::Key(Key::Backspace), "home"),
    ];
    /// How often the frame rate is logged.
    const RATE_MS: u32 = 10_000;

    pub(super) async fn run(
        lcd: &mut St7789,
        ui: &mut Ui,
        node: &mut Node,
        mut strips: DmaTxBuf,
        backlight: &mut Backlight,
    ) -> ! {
        info!("ui-stress: full redraws without pause; screen walk starts at home");

        let (mut step, mut step_at) = (0usize, now_ms());
        // The settings walk first, when built in.
        let mut pre = if SETTINGS_WALK { 0 } else { SETTINGS.len() };
        if SETTINGS_WALK {
            info!("ui-stress: settings walk first (this changes the node's settings)");
        }
        let (mut frames, mut failed, mut rate_at) = (0u32, 0u32, now_ms());
        let mut pass_open = false;
        loop {
            let now = now_ms();
            sync_or_tick(ui, node, &UI_BRIDGE, now);
            while let Ok(ev) = INPUT.try_receive() {
                super::super::note_input();
                ui.input(ev, node, now);
            }
            let in_pre = pre < SETTINGS.len();
            let (dwell, ev, next) = if in_pre { SETTINGS[pre] } else { SCRIPT[step] };
            // The walk waits through the splash, and while a sheet (a storage dialog, an
            // advert sheet) or a backup passphrase is up, so its scripted keys never answer one.
            // The settings walk answers its own sheets.
            if ui.splash_open() || (!in_pre && (ui.sheet_open() || ui.passphrase_open())) {
                step_at = now;
            } else if in_pre && now.wrapping_sub(step_at) >= dwell {
                ui.input(ev, node, now);
                info!(
                    "ui-stress: settings step to {next}: editor {:?}, sheet {}, toast {}",
                    ui.editor(),
                    ui.sheet_open(),
                    ui.toast_open()
                );
                pre += 1;
                step_at = now;
            } else if !in_pre && now.wrapping_sub(step_at) >= dwell {
                ui.input(ev, node, now);
                info!(
                    "ui-stress: step to {next}: screen {:?}, focus {:?}, chat open {}, storage {}, quick reply {}, toast {}, screen on {}",
                    ui.screen(),
                    ui.home_focus(),
                    ui.open_conversation().is_some(),
                    ui.storage_open(),
                    ui.quick_reply_target().is_some(),
                    ui.toast_open(),
                    ui.screen_on()
                );
                step = (step + 1) % SCRIPT.len();
                step_at = now;
            }
            ui.tick(node, now);
            let _ = ui.take_dirty();
            backlight.set_pct(UI_BRIDGE.backlight_pct());
            let (s, f) = paint(lcd, ui, strips, &DirtyList::full(), Pace::Yield).await;
            strips = s;
            let open = ui.passphrase_open();
            if pass_open && !open {
                wipe(&mut strips);
            }
            pass_open = open;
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
