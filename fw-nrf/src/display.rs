//! The TFT UI (feature `display`): boot splash and chime, then the pages of
//! [`crate::pure::ui`], the user button's gestures, the buzzer, and the backlight timeout.
//!
//! It follows ZephCore's button UI (`helpers/ui-button/ui_task.c`): one tap on the user button is
//! the next page, two the LED toggle, three the buzzer toggle, four the GPS toggle, five a flood
//! advert, a one second hold the page's action (BLE, GPS, buzzer, LEDs, message wake, off-grid with a confirming
//! second press, advert, DFU, power off); the second button is the previous page. On a board with
//! one button (the T096) two taps are the previous page and three the LED toggle, as ZephCore's
//! T096 (`pure::taps::tap_action`). A press while the screen is off only wakes it. The toggles that ZephCore persists (LEDs, buzzer, BLE, GPS,
//! off-grid) are sent to the role as wake bits, which saves them in `prefs.json`.
//!
//! The roles are not touched from here. The mesh loop publishes a [`UiSnap`] (unread count, link,
//! recent contacts, new-message edge) and the prefs view with [`publish`]; this task reads them,
//! and asks the mesh loop to act through the wake bits and [`request_halt`].

use core::cell::{Cell, RefCell};
use core::sync::atomic::{AtomicBool, AtomicU8, Ordering};

use embassy_futures::select::{Either, Either3, Either5, select, select3, select5};
use embassy_nrf::gpio::{Input, Output};
use embassy_nrf::spim::{self, Spim};
use embassy_nrf::{bind_interrupts, peripherals};
use embassy_sync::blocking_mutex::Mutex;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::channel::Channel;
use embassy_sync::signal::Signal;
use embassy_time::{Duration, Instant, Timer};
use embedded_hal_async::spi::SpiBus;
use embermesh::ext::battery_curve::BATTERY_CURVE_DEFAULT;
use embermesh::role::MeshEvent;
use embermesh::ui::{
    EV_ADVERT_FLOOD, EV_ADVERT_ZERO_HOP, EV_BLE_OFF, EV_BLE_ON, EV_BUZZER_OFF, EV_BUZZER_ON,
    EV_FIND_STOP, EV_GPS_OFF, EV_GPS_ON, EV_LEDS_OFF, EV_LEDS_ON, EV_MSG_LIGHT_OFF,
    EV_MSG_LIGHT_ON, EV_MSG_WAKE_OFF, EV_MSG_WAKE_ON, EV_OFFGRID_OFF, EV_OFFGRID_ON, MsgKind,
    UiSnap,
};
use heapless::{String, Vec};

use em_app::signals::{FIND_UI, FIND_UNTIL, find_left_ms};

use crate::board::{DisplayHw, DisplaySpec};
#[cfg(feature = "epd")]
use crate::chip::ssd1681::Ssd1681;
use crate::chip::st7735::{Error, St7735};
use crate::pure::blink::msg_flash_allowed;
use crate::pure::epd_sched::FullSchedule;
use crate::pure::find_silence::FindSilence;
use crate::pure::light::{Cause, Light};
use crate::pure::logo_art;
use crate::pure::melody::{self, Note};
use crate::pure::mono::{FrameBuf, HEIGHT, WIDTH};
use crate::pure::redraw::Watch;
use crate::pure::splash;
use crate::pure::taps::{Btn, Gesture, Pad, Swallow, TapAction, tap_action};
use crate::pure::theme;
use crate::pure::ui::{self, Confirm, GpsControl, Info, Link, Live, NoGps, Page, RecentRow};

bind_interrupts!(
    /// The display bus's interrupt (SPIM3; the radio's SPIM2 is bound in `chip::irq`).
    struct DisplayIrqs {
        SPIM3 => spim::InterruptHandler<peripherals::SPI3>;
    }
);

/// How long the boot splash stays before the first page (ZephCore `SPLASH_DURATION_MS`).
const SPLASH: Duration = Duration::from_millis(3000);
/// A second press this soon confirms a destructive action (the T1's
/// `CONFIG_ZEPHCORE_UI_CONFIRM_WINDOW_MS`).
const CONFIRM_MS: u64 = 3000;
/// A second long press on the advert page this soon after the first sends a flood advert too.
/// ZephCore waits 500 ms, which two one second holds cannot meet; the T1's confirm window is used.
const ADVERT_FLOOD_MS: u64 = CONFIRM_MS;
/// How long "Sent!" stays on the advert page.
const ADVERT_FEEDBACK_MS: u64 = 2000;
/// How long "Msg light: on/off" stays up after the toggle.
const MSG_LIGHT_NOTICE_MS: u64 = 2000;

// --- the panel ------------------------------------------------------------------------------

/// What the UI task needs of a panel, so the T1's TFT and the T-Echo's e-paper share it.
trait UiPanel {
    /// The panel keeps its picture without power or a light (e-paper): the UI keeps drawing
    /// while the front light is off, redraws are throttled, and a halt leaves the last picture.
    const BISTABLE: bool;

    /// Brings the panel up and shows `fb` (the splash).
    async fn start(&mut self, fb: &mut FrameBuf) -> Result<(), Error>;
    /// Sends the splash's colour logo straight to the panel, over what [`start`](Self::start)
    /// showed (a TFT; an e-paper's logo is in the frame buffer).
    async fn draw_logo(&mut self) -> Result<(), Error> {
        Ok(())
    }
    /// Shows `fb` if it changed since the last call.
    async fn present(&mut self, fb: &mut FrameBuf) -> Result<(), Error>;
    /// Shows the whole of `fb` now (a notice before a halt).
    async fn show_all(&mut self, fb: &mut FrameBuf) -> Result<(), Error>;
    /// The screen goes dark: a TFT sleeps, an e-paper's controller goes to deep sleep (its picture
    /// stays; the next refresh wakes it). Does nothing if already asleep.
    async fn idle(&mut self) -> Result<(), Error>;
    /// Undoes [`idle`](Self::idle).
    async fn resume(&mut self) -> Result<(), Error>;
    /// Partial refreshes since the last full one (bistable panels only; see `epd_sched`).
    fn partials_since_full(&self) -> u32 {
        0
    }
}

impl<S: SpiBus, O: embedded_hal::digital::OutputPin> UiPanel for St7735<S, O> {
    const BISTABLE: bool = false;

    async fn start(&mut self, fb: &mut FrameBuf) -> Result<(), Error> {
        self.init().await?;
        self.flush_all(fb).await?;
        self.set_display(true).await
    }

    async fn draw_logo(&mut self) -> Result<(), Error> {
        let logo = logo_art::COLOUR;
        let mut rows = logo.rows();
        let (x, y) = splash::LOGO_AT;
        self.draw_window(
            x,
            y,
            usize::from(logo.width),
            usize::from(logo.height),
            &mut |line| {
                rows.next_row(line);
            },
        )
        .await
    }

    async fn present(&mut self, fb: &mut FrameBuf) -> Result<(), Error> {
        self.flush(fb).await.map(|_| ())
    }

    async fn show_all(&mut self, fb: &mut FrameBuf) -> Result<(), Error> {
        self.flush_all(fb).await
    }

    async fn idle(&mut self) -> Result<(), Error> {
        self.set_display(false).await?;
        self.set_sleep(true).await
    }

    async fn resume(&mut self) -> Result<(), Error> {
        self.set_sleep(false).await?;
        self.set_display(true).await
    }
}

#[cfg(feature = "epd")]
impl<S: SpiBus, O: embedded_hal::digital::OutputPin, B: embedded_hal_async::digital::Wait> UiPanel
    for Ssd1681<S, O, B>
{
    const BISTABLE: bool = true;

    async fn start(&mut self, fb: &mut FrameBuf) -> Result<(), Error> {
        self.show_full(fb).await
    }

    async fn present(&mut self, fb: &mut FrameBuf) -> Result<(), Error> {
        Ssd1681::show(self, fb).await.map(|_| ())
    }

    async fn show_all(&mut self, fb: &mut FrameBuf) -> Result<(), Error> {
        self.show_full(fb).await
    }

    async fn idle(&mut self) -> Result<(), Error> {
        self.deep_sleep().await
    }

    /// The controller wakes at the next refresh, which resets it.
    async fn resume(&mut self) -> Result<(), Error> {
        Ok(())
    }

    fn partials_since_full(&self) -> u32 {
        Ssd1681::partials(self)
    }
}

/// The panel this build drives.
#[cfg(not(feature = "epd"))]
type Lcd = St7735<Spim<'static>, Output<'static>>;
/// The panel this build drives.
#[cfg(feature = "epd")]
type Lcd = Ssd1681<Spim<'static>, Output<'static>, Input<'static>>;

// --- what the mesh loop publishes ----------------------------------------------------------

/// The prefs the pages show, copied by the mesh loop about once a second.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PrefsView {
    /// Frequency, kHz.
    pub freq_khz: u32,
    /// Bandwidth, tenths of kHz.
    pub bw_x10: u32,
    /// Spreading factor.
    pub sf: u8,
    /// Coding rate denominator.
    pub cr: u8,
    /// TX power, dBm.
    pub tx_dbm: i8,
    /// Offgrid mode is active.
    pub offgrid: bool,
    /// An off-grid frequency exists for the band (the page can switch it on).
    pub offgrid_avail: bool,
    /// The BLE passkey.
    pub pin: u32,
    /// LoRa sync word.
    pub sync_word: u8,
    /// LoRa preamble length, symbols.
    pub preamble: u16,
    /// Display offset from UTC, minutes.
    pub tz_min: i16,
    /// `leds.hb` mode (decides whether a new message flashes the LED).
    pub leds_hb: u8,
    /// A message leaves a dark screen dark, and an unlit e-paper as it is (`wake_on_msg` 0).
    /// Inverted, so that the default, shown before the first publication, wakes.
    pub msg_wake_off: bool,
}

#[derive(Clone, Copy)]
struct Shared {
    snap: UiSnap,
    rtc: u32,
    prefs: PrefsView,
}

static SHARED: Mutex<CriticalSectionRawMutex, RefCell<Option<Shared>>> =
    Mutex::new(RefCell::new(None));
/// A new message arrived (its kind); the task buzzes and wakes the screen.
static NOTIFY: Signal<CriticalSectionRawMutex, MsgKind> = Signal::new();
/// A pending halt the mesh loop performs: 0 none, 1 BLE DFU, 2 power off.
static HALT_REQ: AtomicU8 = AtomicU8::new(0);
/// The low-battery screen was asked for ([`show_low_battery`]); the task draws it and never
/// returns to the pages.
static LOW_BATTERY: Signal<CriticalSectionRawMutex, ()> = Signal::new();
/// The task reached its loop: the panel is up and [`show_low_battery`] can be honoured.
static ALIVE: AtomicBool = AtomicBool::new(false);
/// How long the low-battery screen stays lit on the TFT before the panel is darkened.
const LOW_BATTERY_HOLD_MS: u32 = 3000;
/// How long the e-paper shows the Msg wake state it asked for ahead of the publication.
const MSG_WAKE_ASKED_MS: u64 = 2000;
/// What a full e-paper refresh may take, so the picture is on the glass before the chip halts.
const LOW_BATTERY_EPD_MS: u32 = 4000;
/// Time for the panel to be drawn and put to sleep around the hold.
const LOW_BATTERY_MARGIN_MS: u32 = 500;
/// Mesh-loop steps that publish the prefs view at once (after a UI request, so the page shows the
/// result without waiting for the once-a-second copy).
static REFRESH: AtomicU8 = AtomicU8::new(0);
/// The GPS driver's hook ([`register_gps`]); [`NoGps`] until one registers.
static GPS: Mutex<CriticalSectionRawMutex, Cell<&'static dyn GpsControl>> =
    Mutex::new(Cell::new(&NoGps));

/// Plugs the GPS driver into the GPS page and its toggles (the page, the four-tap shortcut). Call
/// once at start-up; without it the page reads "GPS: not available".
pub fn register_gps(gps: &'static dyn GpsControl) {
    GPS.lock(|g| g.set(gps));
}

fn gps() -> &'static dyn GpsControl {
    GPS.lock(Cell::get)
}

/// Whether the mesh loop should publish the prefs view now, ahead of its once-a-second copy
/// (true for a few steps after a UI request).
pub fn take_refresh() -> bool {
    let n = REFRESH.load(Ordering::Relaxed);
    if n > 0 {
        REFRESH.store(n - 1, Ordering::Relaxed);
    }
    n > 0
}

/// Sends a UI request to the role and asks for a fresh prefs view.
fn request(ev: MeshEvent) {
    REFRESH.store(3, Ordering::Relaxed);
    em_app::MESH.raise(ev);
}

/// Publishes a snapshot, the clock and the prefs view; signals a new message when the snapshot's
/// running total moved since `last_total` (updated).
pub fn publish(snap: &UiSnap, rtc: u32, prefs: PrefsView, last_total: &mut u32) {
    if snap.queued_total != *last_total {
        *last_total = snap.queued_total;
        NOTIFY.signal(snap.newest);
    }
    SHARED.lock(|s| {
        *s.borrow_mut() = Some(Shared {
            snap: *snap,
            rtc,
            prefs,
        });
    });
}

/// Asks the display task for the low-battery screen and returns how long, in ms, the caller must
/// keep the executor running for it (0 if the panel is not up). On the TFT the screen is lit for
/// [`LOW_BATTERY_HOLD_MS`] and then the panel and backlight go dark; on the e-paper it is drawn
/// once, the controller sleeps, and the picture stays on the glass. Not blocking: the display task
/// runs on the same executor as the mesh loop, which therefore must not halt before this elapses.
pub fn show_low_battery() -> u32 {
    if !ALIVE.load(Ordering::Acquire) {
        return 0;
    }
    LOW_BATTERY.signal(());
    let draw = if Lcd::BISTABLE {
        LOW_BATTERY_EPD_MS
    } else {
        LOW_BATTERY_HOLD_MS
    };
    draw + LOW_BATTERY_MARGIN_MS
}

/// The halt the UI asked for, if any: `Some(true)` BLE DFU, `Some(false)` power off.
pub fn take_halt() -> Option<bool> {
    match HALT_REQ.swap(0, Ordering::AcqRel) {
        1 => Some(true),
        2 => Some(false),
        _ => None,
    }
}

// --- buttons -----------------------------------------------------------------------------

/// What the button sampler tells the UI. Every event names its button.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BtnEvent {
    /// A button went down, debounced (it wakes the screen or ends the splash).
    Press(Btn),
    /// The previous-page button was pressed.
    Prev,
    /// The next-page button finished a gesture.
    Gesture(Gesture),
    /// The previous-page button (the touch pad) was held for a long press.
    PrevLong,
}

static BUTTON_EVENTS: Channel<CriticalSectionRawMutex, BtnEvent, 16> = Channel::new();

/// Waits until `pin` leaves the level last read (`low`). Armed from the level the pad was fed,
/// not the level at arming time (`wait_for_any_edge` reads it again, so a change between the read
/// and the arming was never woken for), and it returns at once if the pin already moved.
async fn changed(pin: &mut Input<'static>, low: bool) {
    if low {
        pin.wait_for_high().await;
    } else {
        pin.wait_for_low().await;
    }
}

/// [`changed`] for a pin the board may not have: without one it never returns.
async fn changed_opt(pin: Option<&mut Input<'static>>, low: bool) {
    match pin {
        Some(pin) => changed(pin, low).await,
        None => core::future::pending().await,
    }
}

/// Samples the two buttons on the interrupt-driven radio executor, so a long job on the thread
/// executor (a flash erase, a P-256 operation) cannot delay a press or release; the timestamps
/// are the real ones, and only the finished events cross to the UI task.
#[embassy_executor::task]
pub async fn button_task(
    mut next: Input<'static>,
    mut prev: Option<Input<'static>>,
    prev_wakes_only: bool,
) {
    let mut pad = Pad::new();
    // Trace state (feature `button-debug`): last raw levels, debounced levels, the timer due.
    let mut raw = (false, false);
    let mut deb = (false, false);
    let mut due = 0u32;
    let mut woke = "boot";
    loop {
        let now = Instant::now().as_millis() as u32;
        // A board with one button (the T096) has no previous-page pin: it reads as released.
        let (next_low, prev_low) = (next.is_low(), prev.as_ref().is_some_and(Input::is_low));
        if next_low != raw.0 || prev_low != raw.1 {
            crate::btrace!(
                "RAW buttons top={} bot={} by={} late={}",
                u8::from(next_low),
                u8::from(prev_low),
                woke,
                if woke == "timer" {
                    now.wrapping_sub(due) as i32
                } else {
                    0
                }
            );
        } else if woke == "timer" && now.wrapping_sub(due) as i32 > 3 {
            crate::btrace!("SAMPLER late {} ms", now.wrapping_sub(due) as i32);
        }
        raw = (next_low, prev_low);
        let s = pad.sample(now, next_low, prev_low);
        let d = pad.down();
        if d != deb {
            crate::btrace!("DEB top={} bot={}", u8::from(d.0), u8::from(d.1));
            deb = d;
        }
        // A full queue (the UI stalled for seconds) drops the event rather than blocking. A
        // gesture and a prev in one sample: the gesture came first (`Sample`).
        if s.next_down {
            send(BtnEvent::Press(Btn::Next));
        }
        if s.prev {
            send(BtnEvent::Press(Btn::Prev));
        }
        if let Some(g) = s.gesture {
            send(BtnEvent::Gesture(g));
        }
        if s.prev && !prev_wakes_only {
            send(BtnEvent::Prev);
        }
        // Only where the second button has no other action (the T-Echo's touch pad).
        if s.prev_long && prev_wakes_only {
            send(BtnEvent::PrevLong);
        }
        let wait = pad.wait_ms(now);
        due = now.wrapping_add(wait);
        woke = match select3(
            Timer::after_millis(u64::from(wait)),
            changed(&mut next, next_low),
            changed_opt(prev.as_mut(), prev_low),
        )
        .await
        {
            Either3::First(()) => "timer",
            Either3::Second(()) => "top-edge",
            Either3::Third(()) => "bot-edge",
        };
    }
}

/// Queues one event for the UI; a full queue drops it.
fn send(ev: BtnEvent) {
    let ok = BUTTON_EVENTS.try_send(ev).is_ok();
    crate::btrace!(
        "SEND {:?} q={} {}",
        ev,
        BUTTON_EVENTS.len(),
        if ok { "ok" } else { "OVERFLOW" }
    );
    let _ = ok;
}

/// Reports thread-executor stalls (feature `button-debug`): a 10 ms tick that came late by more
/// than 15 ms means the UI task (and everything else on the thread executor) could not run.
#[cfg(feature = "button-debug")]
#[embassy_executor::task]
pub async fn stall_task() {
    let mut n = 0u32;
    loop {
        let t0 = Instant::now();
        Timer::after_millis(10).await;
        let late = t0.elapsed().as_millis().saturating_sub(10);
        if late > 15 {
            crate::btrace!("THREAD stall {} ms", late);
        }
        n += 1;
        if n.is_multiple_of(500) {
            crate::btrace!("ALIVE q={}", BUTTON_EVENTS.len());
        }
    }
}

// --- buzzer ---------------------------------------------------------------------------------

/// The melody the buzzer task plays next (a newer one replaces a pending one).
static MELODY: Signal<CriticalSectionRawMutex, &'static [Note]> = Signal::new();

/// Starts a melody and returns at once: the buzzer task plays it, so the UI keeps sampling the
/// buttons (a melody blocking the UI task lost short presses).
async fn play(notes: &'static [Note]) {
    // The alarm owns the buzzer while it sounds; a melody would play stale after it.
    if !ALARM_ON.load(Ordering::Acquire) {
        MELODY.signal(notes);
    }
}

/// The find-me alarm is sounding: the buzzer task repeats [`melody::FIND_ALARM`], muted or not,
/// until this clears, the alert's time is up or a melody is not wanted. Only the UI task writes it.
static ALARM_ON: AtomicBool = AtomicBool::new(false);
/// [`ALARM_ON`] changed.
static ALARM_CHANGED: Signal<CriticalSectionRawMutex, ()> = Signal::new();

/// Starts or stops the find-me alarm.
fn set_alarm(on: bool) {
    if ALARM_ON.swap(on, Ordering::AcqRel) != on {
        ALARM_CHANGED.signal(());
    }
}

/// Plays melodies by toggling the buzzer input, P0 pin `pin` ([`DisplaySpec::buzzer`]), which the
/// board parked low. The T1's is a PAM8904, a tone-in piezo driver that draws under 1 uA while
/// idle low; the ThinkNode M1's is a passive buzzer. While the find-me alarm is on it repeats the alarm instead, and drops
/// any melody asked for meanwhile.
///
/// The tone is made by software: about 5400 timer wakeups a second while a beep sounds, 18% of
/// the time. Radio events preempt it, so a beep can stutter during a receive; that is accepted
/// for the alert.
#[embassy_executor::task]
pub async fn buzzer_task(pin: u8) {
    let mask = 1u32 << pin;
    // Whether the last pass sounded the alarm: its exit drops any melody asked for meanwhile.
    let mut alarmed = false;
    loop {
        if ALARM_ON.load(Ordering::Acquire) {
            if !alarmed {
                // A signal from before this start must not cancel the first cycle.
                ALARM_CHANGED.reset();
                alarmed = true;
            }
            let left = em_app::signals::find_left_ms(Instant::now().as_millis() as u32);
            if left == 0 {
                // Timed out without the UI having stopped it yet.
                ALARM_ON.store(false, Ordering::Release);
                continue;
            }
            // One cycle, cut short by a stop or by the alert's end.
            let _ = select3(
                play_now(mask, &melody::FIND_ALARM),
                ALARM_CHANGED.wait(),
                Timer::after_millis(u64::from(left)),
            )
            .await;
            embassy_nrf::pac::P0.outclr().write(|w| w.0 = mask);
            continue;
        }
        if alarmed {
            alarmed = false;
            MELODY.reset();
        }
        match select(MELODY.wait(), ALARM_CHANGED.wait()).await {
            Either::First(notes) => {
                crate::btrace!("MELODY start {} notes", notes.len());
                // The alarm starting cuts the melody short.
                let _ = select(play_now(mask, notes), ALARM_CHANGED.wait()).await;
                embassy_nrf::pac::P0.outclr().write(|w| w.0 = mask);
                crate::btrace!("MELODY end");
            }
            Either::Second(()) => {}
        }
    }
}

async fn play_now(mask: u32, notes: &[Note]) {
    let p0 = embassy_nrf::pac::P0;
    for &note in notes {
        match melody::half_period_us(note.hz) {
            None => Timer::after_millis(u64::from(note.ms)).await,
            Some(half) => {
                for i in 0..melody::toggles(note) {
                    if i % 2 == 0 {
                        p0.outset().write(|w| w.0 = mask);
                    } else {
                        p0.outclr().write(|w| w.0 = mask);
                    }
                    Timer::after_micros(u64::from(half)).await;
                }
            }
        }
    }
    p0.outclr().write(|w| w.0 = mask);
}

// --- drawing ---------------------------------------------------------------------------------

/// Draws the boot splash (layout in `pure::splash`); on the TFT the logo is sent to the panel
/// after the frame buffer.
fn splash(fb: &mut FrameBuf, s: &Info) {
    splash::render(fb, &s.name, s.version);
}

/// Draws a one-line message in the middle (the DFU and power-off notices).
fn notice(fb: &mut FrameBuf, text: &str) {
    fb.clear();
    let scale = if Lcd::BISTABLE { 2 } else { 1 };
    fb.pen(theme::WARN);
    fb.text(
        WIDTH.saturating_sub(text.len() * 6 * scale) / 2,
        HEIGHT / 2 - 4 * scale,
        text,
        scale,
    );
}

/// Draws the low-battery screen: the title in the theme's error colour (red on the TFT), then the
/// reason for going dark.
fn low_battery_notice(fb: &mut FrameBuf) {
    fb.clear();
    // ZephCore `ui_show_low_battery`: "Low Battery" / "Shutting Down".
    let (title, line) = ("Low Battery", "Shutting Down");
    let small = if Lcd::BISTABLE { 2 } else { 1 };
    fb.pen(theme::ERROR);
    fb.text(
        WIDTH.saturating_sub(title.len() * 12) / 2,
        HEIGHT / 2 - 16,
        title,
        2,
    );
    fb.pen(theme::WHITE);
    fb.text(
        WIDTH.saturating_sub(line.len() * 6 * small) / 2,
        HEIGHT / 2 + 8,
        line,
        small,
    );
}

/// The level that switches a rail or backlight on.
fn level(active_low: bool, on: bool) -> bool {
    on != active_low
}

fn set(pin: &mut Output<'static>, active_low: bool, on: bool) {
    pin.set_level(level(active_low, on).into());
}

/// Switches the backlight or front light, on a board that has one.
fn set_light(pin: &mut Option<Output<'static>>, spec: &DisplaySpec, on: bool) {
    if let Some(p) = pin {
        set(p, spec.backlight_active_low, on);
    }
}

/// Everything the task tracks between events.
struct Ui {
    idx: usize,
    /// The front light (and, on a TFT, the screen).
    light: Light,
    /// The action of the press that woke the screen or ended the splash, consumed.
    swallow: Swallow,
    confirm: (Confirm, Instant),
    /// Until when a second press on the advert page sends a flood advert.
    advert_flood_until: Option<Instant>,
    advert_sent: Option<(bool, Instant)>,
    buzzer_on: bool,
    leds_off: bool,
    /// "Msg light: on/off" is shown until then.
    msg_light_notice: Option<(bool, Instant)>,
    /// E-paper: what the Msg wake page's press asked for, shown until the publication has it.
    msg_wake_asked: Option<(bool, Instant)>,
}

/// The mesh loop's last publication (defaults before the first).
fn shared() -> (UiSnap, u32, PrefsView) {
    match SHARED.lock(|s| *s.borrow()) {
        Some(s) => (s.snap, s.rtc, s.prefs),
        None => (UiSnap::default(), 0, PrefsView::default()),
    }
}

/// The GPS task seen by the UI: the page reads `em_app::gps` and the switch drives it.
struct EmGps;

/// The one instance [`register_gps`] hands the display.
static EM_GPS: EmGps = EmGps;

impl GpsControl for EmGps {
    fn status(&self) -> ui::GpsStatus {
        use embermesh::cli::GpsState as Duty;
        use embermesh::gps::GpsLink;
        let h = em_app::gps::GpsHandle;
        let now_ms = Instant::now().as_millis() as u32;
        let info = h.info(now_ms);
        let duty = match info.state {
            Duty::Standby => ui::GpsState::Standby,
            Duty::Acquiring => ui::GpsState::Acquiring,
            Duty::Off | Duty::Unknown => ui::GpsState::Off,
        };
        ui::gps_status_from(
            h.available(),
            &em_app::gps::state(),
            duty,
            (info.last_fix_age_s != u32::MAX).then_some(info.last_fix_age_s),
            info.next_search_s,
        )
    }

    fn set_enabled(&self, on: bool) {
        em_app::gps::set_on(on);
    }
}

/// Connects the UI to the GPS task (`em_app::gps`): the GPS page and the four-tap/long-press
/// switch. Call once at start-up, before the display task runs.
pub fn connect_gps() {
    register_gps(&EM_GPS);
}

/// The GPS page's state with times quantised to 5 s (the position and clock are cut in
/// [`ui::gps_status_from`]), so an unchanged picture compares equal.
fn gps_status() -> ui::GpsStatus {
    let mut g = gps().status();
    g.last_fix_age_s = g.last_fix_age_s.map(|a| a / 5 * 5);
    g.next_search_s = g.next_search_s / 5 * 5;
    g
}

/// USB power is present. The battery sense reads the charger rail then, so the UI shows "USB".
fn usb_present() -> bool {
    crate::chip::soc::external_power() == Some(true)
}

impl Ui {
    /// The Msg wake state to show: the one just asked for, else the published one.
    fn msg_wake_off(&self, prefs: &PrefsView) -> bool {
        self.msg_wake_asked
            .map_or(prefs.msg_wake_off, |(off, _)| off)
    }

    fn live(&self, now: Instant) -> Live {
        let (snap, rtc, prefs) = shared();
        let mv = crate::board::battery_mv_cached();
        let ble = crate::BLE.link_up.load(Ordering::Relaxed);
        let mut recent: Vec<RecentRow, 4> = Vec::new();
        for i in 0..usize::from(snap.recent_count).min(4) {
            let name = String::try_from(snap.recent_name(i)).unwrap_or_default();
            // Ages to 5 s so an unchanged picture compares equal.
            let age_s = snap.recent[i].age_s / 5 * 5;
            let _ = recent.push(RecentRow { name, age_s });
        }
        let pairing = crate::BLE.pairing_active(now.as_millis() as u32);
        Live {
            battery_mv: mv,
            battery_pct: if mv == 0 {
                0
            } else {
                BATTERY_CURVE_DEFAULT.percent(mv)
            },
            usb: usb_present(),
            uptime_s: (now.as_secs() / 60 * 60) as u32,
            rtc: rtc / 60 * 60,
            unread: snap.unread,
            link: if ble {
                Link::Ble
            } else if snap.app_connected {
                Link::Usb
            } else {
                Link::None
            },
            offgrid: prefs.offgrid,
            recent,
            freq_khz: prefs.freq_khz,
            bw_x10: prefs.bw_x10,
            sf: prefs.sf,
            cr: prefs.cr,
            tx_dbm: prefs.tx_dbm,
            ble_link: ble,
            pairing_pin: pairing.then_some(prefs.pin),
            buzzer_on: self.buzzer_on,
            leds_off: self.leds_off,
            msg_wake_off: self.msg_wake_off(&prefs),
            advert_sent: self.advert_sent.map(|(flood, _)| flood),
            msg_light: self.msg_light_notice.map(|(on, _)| on),
            confirm: if self.confirm.0 != Confirm::None {
                self.confirm.0
            } else {
                Confirm::None
            },
            tx_off: snap.tx_off,
            ble_on: crate::BLE.is_enabled(),
            offgrid_avail: prefs.offgrid_avail,
            gps: gps_status(),
            has_radio_stats: snap.has_radio_stats,
            rx: snap.rx,
            tx: snap.tx,
            rx_err: snap.rx_err,
            noise_floor: snap.noise_floor,
            sync_word: prefs.sync_word,
            preamble: prefs.preamble,
            tz_min: prefs.tz_min,
            time_tag: snap.time_tag.letter(),
        }
    }
}

/// Runs the UI: splash and chime, then pages and buttons until power off. A bus failure leaves the
/// panel unpowered. `buzzer_on`, `leds_off` and `msg_light` are the prefs' state at boot.
#[embassy_executor::task]
pub async fn display_task(
    hw: DisplayHw,
    spec: DisplaySpec,
    info: Info,
    companion: bool,
    buzzer_on: bool,
    leds_off: bool,
    msg_light: bool,
) {
    let DisplayHw {
        spi,
        sck,
        mosi,
        cs,
        dc,
        rst,
        mut power,
        busy,
        mut backlight,
        buttons: _,
    } = hw;
    let mut cfg = spim::Config::default();
    // The SSD1681's write clock is 4 MHz at most; the ST7735S takes 8.
    cfg.frequency = if Lcd::BISTABLE {
        spim::Frequency::M4
    } else {
        spim::Frequency::M8
    };
    let mut bus = Spim::new_txonly(spi, DisplayIrqs, sck, mosi, cfg);
    // SPIM3 loses its ENABLE (it reads back 0, nothing writes it) the first time the CPU sleeps
    // after the peripheral was enabled and before it has finished a transfer, unless USB is
    // active. Measured on the Heltec T1 on battery: the rail settle and the reset pulse are awaits,
    // so the panel's whole init then ran on a disabled SPIM and the screen stayed blank behind a
    // lit backlight. Once one transfer has completed the enable holds for the run. So one byte goes
    // out now, blocking (no sleep) and before any await; the chip select is still high (the board
    // drives it high), so the panel ignores it.
    let _ = bus.blocking_write(&[0]);
    #[cfg(not(feature = "epd"))]
    let mut lcd: Lcd = {
        let _ = (busy, spec.quarter_turn);
        St7735::new(bus, cs, dc, rst, spec.panel)
    };
    #[cfg(feature = "epd")]
    let mut lcd: Lcd = match busy {
        Some(busy) => Ssd1681::new(bus, cs, dc, rst, busy, spec.quarter_turn),
        None => {
            log::warn!("display: no BUSY pin");
            return;
        }
    };
    // No buzzer on the board: no startup chime or message melodies, and no buzzer task.
    let has_buzzer = spec.buzzer.is_some();
    let buzzer_on = buzzer_on && has_buzzer;
    let timeout_ms = spec.backlight_timeout_s.saturating_mul(1000);

    if let Some(p) = power.as_mut() {
        set(p, spec.power_active_low, true);
    }
    Timer::after_millis(u64::from(spec.power_settle_ms)).await;

    let mut fb = FrameBuf::new();
    splash(&mut fb, &info);
    let started = lcd.start(&mut fb).await;
    crate::btrace!("display: start ok={}", started.is_ok());
    // Before the light comes on, so the logo does not visibly paint in.
    if started.is_ok() && lcd.draw_logo().await.is_err() {
        log::warn!("display: logo not drawn");
    }
    if started.is_err() {
        log::warn!("display: bus error, panel off");
        if let Some(p) = power.as_mut() {
            set(p, spec.power_active_low, false);
        }
        return;
    }
    let ms = || Instant::now().as_millis() as u32;
    let light = Light::boot(
        spec.manual_light,
        msg_light,
        ms(),
        SPLASH.as_millis() as u32 + timeout_ms,
    );
    // A manual light stays off at boot.
    set_light(&mut backlight, &spec, light.lit());
    if buzzer_on {
        play(&melody::STARTUP).await;
    }

    ALIVE.store(true, Ordering::Release);
    let pages = ui::pages(companion, has_buzzer);
    let mut u = Ui {
        idx: 0,
        light,
        swallow: Swallow::new(),
        confirm: (Confirm::None, Instant::now()),
        advert_flood_until: None,
        advert_sent: None,
        buzzer_on,
        leds_off,
        msg_light_notice: None,
        msg_wake_asked: None,
    };
    // The splash stays up for its time unless a button is pressed.
    let mut splash_until = Some(Instant::now() + SPLASH);
    let mut drawn: Option<ui::Frame> = None;
    // Something asked for a redraw. A bistable panel redraws only for a reason (a message, a
    // button, a page change, a GPS fix, a pairing PIN, a battery move of 10 points), never on a
    // timer: the clock and uptime catch up when it redraws for another reason.
    let mut forced = true;
    let mut watch = Watch::new();
    let mut usb_seen = usb_present();
    // When the e-paper's full refresh may run (not while the user is paging).
    let mut sched = FullSchedule::new();
    // The find-me alert is up (the screen shows it, the alarm sounds), and whether the light was
    // lit before it started.
    let mut find_on = false;
    let mut light_before_find = false;
    let mut find_secs_shown = u32::MAX;
    // A press silenced the alert here (the alarm and the overlay) for this `FIND_UNTIL`. The role
    // is the only one that clears `FIND_UNTIL`; if its stop does not show within about 2 s the
    // device stays quiet and the buttons stop being used up.
    let mut find_silence = FindSilence::new();
    loop {
        let now = Instant::now();
        let until = FIND_UNTIL.load(Ordering::Acquire);
        find_silence.sync(until);
        let find_left = if find_silence.silenced() {
            0
        } else {
            find_left_ms(ms())
        };
        if find_left > 0 {
            if !find_on {
                find_on = true;
                find_secs_shown = u32::MAX;
                splash_until = None;
                light_before_find = u.light.lit();
                // The alarm sounds even when the buzzer is muted, but only where there is one.
                set_alarm(has_buzzer);
            }
            // Hold the light on, waking the panel if it slept (the light was off).
            let was_lit = u.light.lit();
            u.light.force_on(ms(), 2000);
            if !was_lit {
                wake(&mut lcd, &mut backlight, &spec).await;
            }
            // A TFT redraws each second; a bistable panel once, at the start.
            let secs = ui::find_secs(find_left);
            if secs != find_secs_shown && (!Lcd::BISTABLE || find_secs_shown == u32::MAX) {
                find_secs_shown = secs;
                ui::render_find(&mut fb, (!Lcd::BISTABLE).then_some(secs));
                let shown = if Lcd::BISTABLE {
                    lcd.show_all(&mut fb).await
                } else {
                    lcd.present(&mut fb).await
                };
                if shown.is_err() {
                    log::warn!("display: bus error");
                }
            }
        } else if find_on {
            find_on = false;
            set_alarm(false);
            // Back to the pages: the normal timeout runs from now; a manual light that was off
            // before goes off again.
            let keep = light_before_find || !spec.manual_light;
            u.light.force_on(ms(), if keep { timeout_ms } else { 0 });
            drawn = None;
            forced = true;
        }
        // Timed state.
        if splash_until.is_some_and(|t| now >= t) {
            splash_until = None;
        }
        // A notice that runs out changes the picture, so it is a reason to redraw.
        if u.confirm.0 != Confirm::None && now >= u.confirm.1 {
            u.confirm.0 = Confirm::None;
            forced = true;
        }
        if u.advert_sent.is_some_and(|(_, t)| now >= t) {
            u.advert_sent = None;
            forced = true;
        }
        if u.msg_light_notice.is_some_and(|(_, t)| now >= t) {
            u.msg_light_notice = None;
            forced = true;
        }
        if u.msg_wake_asked.is_some_and(|(_, t)| now >= t) {
            u.msg_wake_asked = None;
        }
        // The Msg wake page is redrawn when the state on the glass is not the one to show: the
        // command changed it, or a press did not take.
        if pages.get(u.idx) == Some(&Page::MsgWake)
            && drawn
                .as_ref()
                .is_some_and(|f| f.live.msg_wake_off != u.msg_wake_off(&shared().2))
        {
            forced = true;
        }
        if u.advert_flood_until.is_some_and(|t| now >= t) {
            u.advert_flood_until = None;
        }
        // The cable going in or out changes the battery readout, which is a reason to redraw.
        let usb = usb_present();
        if usb != usb_seen {
            usb_seen = usb;
            forced = true;
        }
        if Lcd::BISTABLE {
            let (mv, pairing) = (
                crate::board::battery_mv_cached(),
                crate::BLE.pairing_active(now.as_millis() as u32),
            );
            let pct = (mv != 0).then(|| BATTERY_CURVE_DEFAULT.percent(mv));
            forced |= watch.observe(pct, gps_status().fix, pairing);
        }
        // A bistable panel keeps its picture, so it is redrawn with the light off too; but only
        // for a reason. Its full refresh (which clears the ghosts of the partial ones) is part of
        // such a redraw, and only once the buttons have been quiet (a lit TFT-style screen that
        // sleeps counts as quiet; a manual light does not mean idle), so it never blinds the UI
        // while somebody is paging.
        let full_due = Lcd::BISTABLE
            && splash_until.is_none()
            && sched.full_due(
                lcd.partials_since_full(),
                now.as_millis() as u32,
                !u.light.lit() && !u.light.manual(),
            );
        let may_draw = (u.light.lit() || Lcd::BISTABLE)
            && !find_on
            && splash_until.is_none()
            && (!Lcd::BISTABLE || forced || drawn.is_none());
        if may_draw {
            let frame = ui::Frame {
                idx: u.idx,
                live: u.live(now),
            };
            if ui::needs_redraw(drawn.as_ref(), &frame) {
                crate::btrace!("FLUSH begin page={} full={}", u.idx, u8::from(full_due));
                let t0 = Instant::now();
                ui::render(&mut fb, &info, &frame.live, pages, u.idx);
                let shown = if full_due {
                    lcd.show_all(&mut fb).await
                } else {
                    lcd.present(&mut fb).await
                };
                if shown.is_err() {
                    log::warn!("display: bus error");
                }
                crate::btrace!("FLUSH end {} ms", t0.elapsed().as_millis());
                watch.drawn(
                    (frame.live.battery_mv != 0).then_some(frame.live.battery_pct),
                    shown.is_ok(),
                );
                drawn = Some(frame);
            }
            forced = false;
        }
        // A bistable panel redrawn with the light off (a message, say) wakes the controller for
        // that refresh; it goes back to sleep at once. Not during the splash, whose next refresh
        // would then be a full one.
        if Lcd::BISTABLE && !u.light.lit() && splash_until.is_none() && lcd.idle().await.is_err() {
            log::warn!("display: bus error going to sleep");
        }
        if u.light.tick(now.as_millis() as u32) {
            set_light(&mut backlight, &spec, false);
            if lcd.idle().await.is_err() {
                log::warn!("display: bus error going to sleep");
            }
        }

        // Everything the buttons queued, in order: presses that arrived during a refresh are
        // applied together and the next redraw shows only the final page.
        let mut batch: heapless::Vec<BtnEvent, 16> = heapless::Vec::new();
        // While the find-me alert is up, wake when the seconds shown change.
        let tick_ms = if find_on {
            ((find_left_ms(ms()).max(1) - 1) % 1000) + 1
        } else {
            1000
        };
        match select5(
            Timer::after_millis(u64::from(tick_ms)),
            BUTTON_EVENTS.receive(),
            NOTIFY.wait(),
            LOW_BATTERY.wait(),
            FIND_UI.wait(),
        )
        .await
        {
            Either5::First(()) | Either5::Fifth(()) => {}
            Either5::Second(ev) => {
                let _ = batch.push(ev);
            }
            Either5::Fourth(()) => {
                // The role stops the alert on low battery; the alarm goes quiet here too.
                set_alarm(false);
                low_battery(
                    &mut u,
                    &mut Screen {
                        fb: &mut fb,
                        lcd: &mut lcd,
                        spec: &spec,
                        backlight: &mut backlight,
                        power: power.as_mut(),
                    },
                )
                .await
            }
            Either5::Third(kind) => {
                // An incoming message redraws a bistable panel; it lights the front light only
                // where the light follows the UI or "light on message" is on. With "Msg wake"
                // off it does neither while the light is off.
                crate::btrace!("UI notify {:?} on={}", kind, u8::from(u.light.lit()));
                // A new message: buzz unless an app is there to receive it, and wake the screen
                // if the user wants that (ZephCore only buzzes; the wake is this port's addition).
                let connected = u.live(Instant::now()).link != Link::None;
                // The LED flashes for a message with no app to take it, as ZephCore.
                if msg_flash_allowed(shared().2.leds_hb, u.leds_off, connected) {
                    crate::board::flash_msg_led();
                }
                if u.buzzer_on && !connected {
                    play(match kind {
                        MsgKind::Contact => &melody::MSG_CONTACT[..],
                        _ => &melody::MSG_CHANNEL[..],
                    })
                    .await;
                }
                let wake_on_msg = !shared().2.msg_wake_off;
                forced |= watch.message(wake_on_msg, u.light.lit());
                if u.light
                    .event(Cause::Message { wake: wake_on_msg }, ms(), timeout_ms)
                {
                    wake(&mut lcd, &mut backlight, &spec).await;
                }
            }
        }

        while let Ok(ev) = BUTTON_EVENTS.try_receive() {
            if batch.push(ev).is_err() {
                break;
            }
        }
        // A bare touch of the light key only lights: nothing for the e-paper to redraw, unless a
        // message arrived that it has not shown.
        let acts = batch
            .iter()
            .any(|e| !(spec.manual_light && matches!(e, BtnEvent::Press(Btn::Prev))));
        if !batch.is_empty() && watch.buttons(acts) {
            forced = true;
            if watch.held() {
                // Draw even if the frame is the same: the last refresh may have failed.
                drawn = None;
            }
            sched.activity(ms());
        }

        for ev in batch {
            crate::btrace!(
                "UI deq {:?} q={} on={}",
                ev,
                BUTTON_EVENTS.len(),
                u8::from(u.light.lit())
            );
            // The alert: any press stops it and is used up, with the gesture it starts.
            if find_on || find_silence.swallowing(ms()) {
                if let BtnEvent::Press(b) = ev {
                    u.swallow.arm(b, ms());
                }
                // Ask the role to stop it, and silence it here at once in case the event is lost.
                request(EV_FIND_STOP);
                set_alarm(false);
                if find_on {
                    find_silence.silence(FIND_UNTIL.load(Ordering::Acquire), ms());
                }
                continue;
            }
            let mut gesture = None;
            let mut prev_pressed = false;
            let mut woke_by_press = None;
            match ev {
                BtnEvent::Press(b) => woke_by_press = Some(b),
                BtnEvent::Prev => prev_pressed = true,
                BtnEvent::Gesture(g) => gesture = Some(g),
                BtnEvent::PrevLong => {
                    toggle_msg_light(&mut u);
                    u.light.event(Cause::Button, ms(), timeout_ms);
                    forced = true;
                }
            }
            if let Some(b) = woke_by_press {
                // The light key lights; any other press only keeps a lit light on, unless the
                // light follows the UI (then it lights too). On a board with no light, and so no
                // light key, any press counts as the key: "lit" then only means that the e-paper
                // controller stays awake for that time. Otherwise it would go to deep sleep after
                // each redraw, and every page turn would be a slow full refresh.
                let cause = if spec.manual_light && (b == Btn::Prev || backlight.is_none()) {
                    Cause::Key
                } else {
                    Cause::Button
                };
                let lit_now = u.light.event(cause, ms(), timeout_ms);
                if lit_now {
                    wake(&mut lcd, &mut backlight, &spec).await;
                }
                if splash_until.take().is_some() {
                    // Any press ends the splash and is consumed (ZephCore: it opens the first page).
                    crate::btrace!("ACT end-splash, arm swallow {:?}", b);
                    u.swallow.arm(b, ms());
                } else if lit_now && !spec.manual_light {
                    // The press that woke the screen only wakes it.
                    crate::btrace!("ACT wake, arm swallow {:?}", b);
                    u.swallow.arm(b, ms());
                }
                if !(spec.manual_light && b == Btn::Prev) {
                    drawn = None;
                }
            }
            // The action of the press that woke the screen is consumed: only that button's, so a
            // quick press of the other button still acts; the mark expires, so a press that never
            // makes a gesture cannot eat a later tap.
            if prev_pressed {
                if u.swallow.take(Btn::Prev, ms()) {
                    crate::btrace!("ACT prev SWALLOWED");
                } else {
                    u.idx = ui::prev(u.idx, pages.len());
                    crate::btrace!("ACT prev -> page {}", u.idx);
                    // Redrawn by the frame check (the page is in it); also marked to be sure.
                    drawn = None;
                }
            }
            if let Some(g) = gesture {
                u.light.event(Cause::Button, ms(), timeout_ms);
                if u.swallow.take(Btn::Next, ms()) {
                    crate::btrace!("ACT {:?} SWALLOWED", g);
                } else {
                    crate::btrace!("ACT {:?} on page {}", g, u.idx);
                    act(
                        g,
                        &mut u,
                        pages,
                        &mut Screen {
                            fb: &mut fb,
                            lcd: &mut lcd,
                            spec: &spec,
                            backlight: &mut backlight,
                            power: power.as_mut(),
                        },
                    )
                    .await;
                    // Whatever the action changed is shown at the top of the loop.
                    drawn = None;
                }
            }
        }
    }
}

/// Wakes the panel: sleep out, display on, backlight on. The light's state was set by the caller.
async fn wake(lcd: &mut Lcd, backlight: &mut Option<Output<'static>>, spec: &DisplaySpec) {
    if lcd.resume().await.is_err() {
        log::warn!("display: bus error waking");
    }
    set_light(backlight, spec, true);
}

/// Flips "light on message", saves it and shows the new state for a moment.
fn toggle_msg_light(u: &mut Ui) {
    let on = u.light.toggle_msg_light();
    request(if on {
        EV_MSG_LIGHT_ON
    } else {
        EV_MSG_LIGHT_OFF
    });
    u.msg_light_notice = Some((
        on,
        Instant::now() + Duration::from_millis(MSG_LIGHT_NOTICE_MS),
    ));
}

async fn send_advert(u: &mut Ui, flood: bool, now: Instant) {
    em_app::MESH.raise(if flood {
        EV_ADVERT_FLOOD
    } else {
        EV_ADVERT_ZERO_HOP
    });
    u.advert_sent = Some((flood, now + Duration::from_millis(ADVERT_FEEDBACK_MS)));
    if u.buzzer_on {
        play(&melody::BEEP_2).await;
    }
}

/// The panel and its switches, lent to the actions.
struct Screen<'a> {
    fb: &'a mut FrameBuf,
    lcd: &'a mut Lcd,
    spec: &'a DisplaySpec,
    backlight: &'a mut Option<Output<'static>>,
    power: Option<&'a mut Output<'static>>,
}

/// One gesture's action (`ui_task.c` `ui_input_cb`).
async fn act(g: Gesture, u: &mut Ui, pages: &[Page], scr: &mut Screen<'_>) {
    let now = Instant::now();
    match g {
        Gesture::Taps(n) => {
            match tap_action(n, scr.spec.single_button, scr.spec.buzzer.is_some()) {
                Some(TapAction::NextPage) => u.idx = ui::next(u.idx, pages.len()),
                Some(TapAction::PrevPage) => u.idx = ui::prev(u.idx, pages.len()),
                Some(TapAction::Leds) => toggle_leds(u).await,
                Some(TapAction::Buzzer) => toggle_buzzer(u).await,
                Some(TapAction::Gps) => toggle_gps(u).await,
                Some(TapAction::FloodAdvert) => send_advert(u, true, now).await,
                None => {}
            }
        }
        Gesture::Long => match pages.get(u.idx).copied() {
            Some(Page::Advert) => {
                // First press: zero-hop now. A second inside the window: flood as well.
                if u.advert_flood_until.take().is_some() {
                    send_advert(u, true, now).await;
                } else {
                    send_advert(u, false, now).await;
                    u.advert_flood_until = Some(now + Duration::from_millis(ADVERT_FLOOD_MS));
                }
            }
            Some(Page::Bluetooth) => toggle_ble(),
            Some(Page::Gps) => toggle_gps(u).await,
            Some(Page::Buzzer) => toggle_buzzer(u).await,
            Some(Page::Leds) => toggle_leds(u).await,
            Some(Page::MsgWake) => toggle_msg_wake(u, now),
            Some(Page::Offgrid) => offgrid_press(u, now),
            Some(Page::Dfu) => confirm(u, Confirm::Dfu, now, scr).await,
            Some(Page::Shutdown) => confirm(u, Confirm::Shutdown, now, scr).await,
            _ => {}
        },
    }
}

async fn toggle_leds(u: &mut Ui) {
    u.leds_off = !u.leds_off;
    crate::board::LEDS_OFF.store(u.leds_off, Ordering::Relaxed);
    request(if u.leds_off { EV_LEDS_OFF } else { EV_LEDS_ON });
    if u.buzzer_on {
        play(if u.leds_off {
            &melody::LED_OFF[..]
        } else {
            &melody::LED_ON[..]
        })
        .await;
    }
}

/// Sound is on: play the "off" melody, then mute; muted: unmute, then play the "on" melody.
async fn toggle_buzzer(u: &mut Ui) {
    if u.buzzer_on {
        play(&melody::BUZZER_OFF).await;
        u.buzzer_on = false;
    } else {
        u.buzzer_on = true;
        play(&melody::BUZZER_ON).await;
    }
    // Persisted as `buzzer_quiet`, as ZephCore. The T1 has no vibration motor, so there is no
    // vibrate step: sound or silent only.
    request(if u.buzzer_on {
        EV_BUZZER_ON
    } else {
        EV_BUZZER_OFF
    });
}

/// Switches BLE on or off (the Bluetooth page's press). The switch acts at once; the role saves
/// it as `ble_off`.
fn toggle_ble() {
    let on = !crate::BLE.is_enabled();
    crate::BLE.set_enabled(on);
    request(if on { EV_BLE_ON } else { EV_BLE_OFF });
}

/// Switches the GPS (the page's press and four taps): nothing if there is no receiver.
async fn toggle_gps(u: &mut Ui) {
    let g = gps();
    let st = g.status();
    if !st.available {
        log::info!("gps toggle ignored: GPS not available");
        return;
    }
    let on = !st.enabled;
    g.set_enabled(on);
    if u.buzzer_on {
        play(if on {
            &melody::GPS_ON[..]
        } else {
            &melody::GPS_OFF[..]
        })
        .await;
    }
    request(if on { EV_GPS_ON } else { EV_GPS_OFF });
}

/// The Msg wake page's press: asks for the other state of the shown one.
fn toggle_msg_wake(u: &mut Ui, now: Instant) {
    let off = !u.live(now).msg_wake_off;
    request(if off { EV_MSG_WAKE_OFF } else { EV_MSG_WAKE_ON });
    // The e-paper is redrawn at once, before the role publishes the new pref, and not again.
    if Lcd::BISTABLE {
        u.msg_wake_asked = Some((off, now + Duration::from_millis(MSG_WAKE_ASKED_MS)));
    }
}

/// The Offgrid page's press: the first arms the confirmation (only where it can do something), a
/// second inside the window switches the mode.
fn offgrid_press(u: &mut Ui, now: Instant) {
    let l = u.live(now);
    if u.confirm.0 == Confirm::Offgrid && now < u.confirm.1 {
        u.confirm.0 = Confirm::None;
        request(if l.offgrid {
            EV_OFFGRID_OFF
        } else {
            EV_OFFGRID_ON
        });
    } else if l.offgrid || l.offgrid_avail {
        u.confirm = (Confirm::Offgrid, now + Duration::from_millis(CONFIRM_MS));
    }
}

/// The low-battery screen: lit and drawn (the screen is woken if it slept), held on the TFT, then
/// the panel is put to sleep and its rail and backlight switched off, as for a user power-off. The
/// e-paper keeps the picture. The mesh loop halts the chip once its own wait is over.
async fn low_battery(u: &mut Ui, scr: &mut Screen<'_>) -> ! {
    // A bistable panel shows the notice on its own; a manual light stays off.
    if !u.light.lit() && !scr.spec.manual_light {
        u.light.force_on(Instant::now().as_millis() as u32, 0);
        wake(scr.lcd, scr.backlight, scr.spec).await;
    }
    low_battery_notice(scr.fb);
    if scr.lcd.show_all(scr.fb).await.is_err() {
        log::warn!("display: bus error");
    }
    if !Lcd::BISTABLE {
        Timer::after_millis(u64::from(LOW_BATTERY_HOLD_MS)).await;
    }
    if scr.lcd.idle().await.is_err() {
        log::warn!("display: bus error going to sleep");
    }
    set_light(scr.backlight, scr.spec, false);
    if let Some(p) = scr.power.as_deref_mut() {
        set(p, scr.spec.power_active_low, false);
    }
    core::future::pending().await
}

/// The first press arms the confirmation, a second inside the window runs the action.
async fn confirm(u: &mut Ui, what: Confirm, now: Instant, scr: &mut Screen<'_>) {
    if u.confirm.0 != what || now >= u.confirm.1 {
        u.confirm = (what, now + Duration::from_millis(CONFIRM_MS));
        return;
    }
    let dfu = what == Confirm::Dfu;
    notice(scr.fb, if dfu { "BLE DFU..." } else { "Powering off..." });
    if scr.lcd.show_all(scr.fb).await.is_err() {
        log::warn!("display: bus error");
    }
    // The shutdown melody plays even when muted only in ZephCore's quiet-LED variant; here it
    // follows the buzzer mode.
    if u.buzzer_on {
        play(&melody::SHUTDOWN).await;
    }
    // Let the melody finish (it plays in the buzzer task).
    let tune = if u.buzzer_on {
        melody::duration_ms(&melody::SHUTDOWN)
    } else {
        0
    };
    Timer::after_millis(500 + u64::from(tune)).await;
    // The GPIO levels survive System OFF: darken and unpower the panel first, or the backlight
    // stays lit through "power off".
    if scr.lcd.idle().await.is_err() {
        log::warn!("display: bus error going to sleep");
    }
    set_light(scr.backlight, scr.spec, false);
    if let Some(p) = scr.power.as_deref_mut() {
        set(p, scr.spec.power_active_low, false);
    }
    HALT_REQ.store(if dfu { 1 } else { 2 }, Ordering::Release);
    em_app::MESH.raise(embermesh::role::MeshEvent::TIMER);
    // The mesh loop halts the chip; wait for it.
    core::future::pending::<()>().await;
}
