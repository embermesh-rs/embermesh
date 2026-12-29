//! The T-Deck keyboard and trackball.
//!
//! The keyboard is an ESP32-C3 on I2C0 at address 0x55 (100 kHz): each read returns one byte, the
//! code of the last key pressed, or 0 when there was none. It is polled every [`POLL_MS`] while
//! the screen is on and every [`POLL_OFF_MS`] while it is off (the keyboard keeps the key until
//! it is read). When the screen goes off the touch controller is put to sleep and the keyboard's
//! backlight is turned off ([`KB_LIGHT_OFF`], retried); when it comes on the controller is woken. The
//! trackball's four direction lines pulse low as the ball rolls: falling edges are counted per
//! direction and every [`BALL_EDGES_PER_STEP`] of them make one step. The click (GPIO0) is
//! debounced for [`CLICK_DEBOUNCE_MS`].
//!
//! With Lua apps a press of the trackball has more meanings, by its length and by where the app is: a click,
//! leaving the app, closing it ([`crate::pure::app_back::Press`]). [`press_task`] follows it, and the UI task
//! does what comes of it.
//!
//! While an app has the screen, two keys do what holding the trackball for two seconds does: Shift+$, and
//! Alt+Backspace on newer keyboards ([`crate::pure::close_keys`]). Shift+$ then goes neither to the app
//! nor to the UI. Like the hold, both light a dark screen. With the app in the background both are
//! ordinary keys of the UI.
//!
//! The touch controller on the same bus is read on the same tick ([`super::touch`]).
//!
//! The events go to the UI task through [`INPUT`] (dropped when it is full). Key bytes are
//! message text, so only the codes of non-printable keys are logged (at INFO, to map the keyboard);
//! trackball steps and clicks at DEBUG. I2C errors are logged at DEBUG and the poll goes on.

use core::sync::atomic::{AtomicU32, Ordering};

use em_ui::{InputEvent, Key};
use embassy_executor::Spawner;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::channel::Channel;
use embassy_time::Timer;
use esp_hal::Blocking;
use esp_hal::gpio::{AnyPin, Input, InputConfig, Pull};
use esp_hal::i2c::master::{Config as I2cConfig, I2c};
#[cfg(feature = "lua-apps")]
use esp_hal::i2c::master::{Error as I2cError, SoftwareTimeout};
use esp_hal::peripherals::I2C0;
use esp_hal::time::Rate;
use log::{debug, error, info, warn};

use super::touch::{self, Touch};
#[cfg(feature = "lua-apps")]
use crate::pure::app_back::{Held, Place, Press};
#[cfg(feature = "lua-apps")]
use crate::pure::app_events::waits_since;
#[cfg(feature = "lua-apps")]
use crate::pure::close_keys::{CloseKeys, Keyboard};
#[cfg(feature = "lua-apps")]
use crate::pure::tdeck_power::BusWatch;
use crate::pure::tdeck_power::{
    KB_LIGHT_OFF, KbLightOff, POLL_OFF_MS, ScreenEdge, ScreenEdges, poll_ms,
};

/// The keyboard's I2C address.
pub const KEYBOARD_ADDR: u8 = 0x55;
/// How often the keyboard is read while the screen is on.
pub const POLL_MS: u64 = crate::pure::tdeck_power::POLL_ON_MS;
/// Falling edges on one direction line that make one trackball step.
pub const BALL_EDGES_PER_STEP: u32 = 3;
/// How long the click must stay low to count.
pub const CLICK_DEBOUNCE_MS: u64 = 8;

/// The longest a transfer on the bus may take. The longest one there is needs less than 1 ms, but a
/// keyboard that is asked for more bytes than it has may hold the clock, and this thread with it.
/// While the bus is held, `esp-hal` may add up to 50 ms before the transfer and 50 ms after it, in which it
/// tries to clear the bus. [`BusWatch`] keeps that from taking all of the thread's time.
#[cfg(feature = "lua-apps")]
const TRANSFER_MAX: esp_hal::time::Duration = esp_hal::time::Duration::from_millis(20);

/// The input events for the UI task.
pub static INPUT: Channel<CriticalSectionRawMutex, InputEvent, 32> = Channel::new();

/// The keyboard and trackball pins, from [`super::start`].
pub struct InputParts {
    /// The keyboard's I2C controller.
    pub i2c: I2C0<'static>,
    /// I2C SDA.
    pub sda: AnyPin<'static>,
    /// I2C SCL.
    pub scl: AnyPin<'static>,
    /// Trackball direction lines: up, down, left, right.
    pub ball: [AnyPin<'static>; 4],
    /// Trackball click.
    pub click: AnyPin<'static>,
    /// The touch controller's interrupt line (GPIO16), handed to [`super::touch::Touch`].
    pub touch_int: Input<'static>,
}

impl core::fmt::Debug for InputParts {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("InputParts").finish_non_exhaustive()
    }
}

/// Falling edges seen on each direction line (up, down, left, right), wrapping.
static BALL_EDGES: [AtomicU32; 4] = [const { AtomicU32::new(0) }; 4];

/// Index of each direction in [`BALL_EDGES`].
const UP: usize = 0;
const DOWN: usize = 1;
const LEFT: usize = 2;
const RIGHT: usize = 3;

/// Hands an event to the UI task; a full queue drops it (the user presses again).
fn emit(ev: InputEvent) {
    match ev {
        // Printable keys are message text: never logged. Other codes only at DEBUG (bytes from
        // 0x80 up could be text too).
        InputEvent::Key(Key::Other(b)) => debug!("input: key 0x{b:02x}"),
        InputEvent::Key(_) => {}
        InputEvent::Ball { dx, dy } => debug!("input: ball dx={dx} dy={dy}"),
        InputEvent::Click => debug!("input: click"),
        InputEvent::Touch { x, y, phase } => debug!("input: touch {phase:?} x={x} y={y}"),
    }
    if !queue(ev) {
        debug!("input: queue full, event dropped");
    }
}

/// Puts an input in the queue, if there is room.
// Inlined, so that images without apps stay as they were.
#[inline(always)]
pub(super) fn queue(ev: InputEvent) -> bool {
    let ok = INPUT.try_send(ev).is_ok();
    #[cfg(feature = "lua-apps")]
    if ok {
        made();
    }
    ok
}

/// How long a direction's left-over edges (fewer than a step) are kept without a new edge: a
/// slow nudge long ago must not add to the next roll.
const BALL_REMAINDER_MS: u64 = 300;

/// Turns edge counts into whole steps, keeping the remainder per direction for a short while.
#[derive(Debug, Default)]
struct BallSteps {
    seen: [u32; 4],
    left_over: [u32; 4],
    /// When each direction last had a new edge (milliseconds).
    last_edge_ms: [u64; 4],
}

impl BallSteps {
    /// Steps since the last call from the edge counters `now` (wrapping counts) at time `now_ms`,
    /// as `(dx, dy)`. A remainder older than [`BALL_REMAINDER_MS`] is dropped.
    fn update(&mut self, now: [u32; 4], now_ms: u64) -> (i8, i8) {
        let mut steps = [0u32; 4];
        for i in 0..4 {
            let new = now[i].wrapping_sub(self.seen[i]);
            self.seen[i] = now[i];
            if new > 0 {
                self.last_edge_ms[i] = now_ms;
            } else if now_ms.saturating_sub(self.last_edge_ms[i]) > BALL_REMAINDER_MS {
                self.left_over[i] = 0;
            }
            let edges = new + self.left_over[i];
            steps[i] = edges / BALL_EDGES_PER_STEP;
            self.left_over[i] = edges % BALL_EDGES_PER_STEP;
        }
        let axis = |pos: u32, neg: u32| -> i8 {
            let d = i64::from(pos) - i64::from(neg);
            // Clamped into i8; more steps than that in one poll are not a real roll.
            d.clamp(i64::from(i8::MIN), i64::from(i8::MAX)) as i8
        };
        (
            axis(steps[RIGHT], steps[LEFT]),
            axis(steps[DOWN], steps[UP]),
        )
    }
}

/// Starts the keyboard poll, the four edge counters and the click watcher.
pub fn start(spawner: Spawner, parts: InputParts) {
    let InputParts {
        i2c,
        sda,
        scl,
        ball,
        click,
        touch_int,
    } = parts;
    let up = |p: AnyPin<'static>| Input::new(p, InputConfig::default().with_pull(Pull::Up));
    let [u, d, l, r] = ball;
    for (i, pin) in [(UP, u), (DOWN, d), (LEFT, l), (RIGHT, r)] {
        match ball_edge_task(up(pin), i) {
            Ok(t) => spawner.spawn(t),
            Err(e) => error!("cannot spawn a trackball task: {e:?}"),
        }
    }
    #[cfg(feature = "lua-apps")]
    let click = press_task(up(click));
    #[cfg(not(feature = "lua-apps"))]
    let click = click_task(up(click));
    match click {
        Ok(t) => spawner.spawn(t),
        Err(e) => error!("cannot spawn the click task: {e:?}"),
    }
    let cfg = I2cConfig::default().with_frequency(Rate::from_khz(100));
    #[cfg(feature = "lua-apps")]
    let cfg = cfg.with_software_timeout(SoftwareTimeout::Transaction(TRANSFER_MAX));
    match I2c::new(i2c, cfg) {
        Ok(bus) => match keyboard_task(bus.with_sda(sda).with_scl(scl), touch_int) {
            Ok(t) => spawner.spawn(t),
            Err(e) => error!("cannot spawn the keyboard task: {e:?}"),
        },
        Err(e) => error!("keyboard: I2C0 refused its configuration: {e:?}"),
    }
}

/// Counts the falling edges of one trackball direction line.
#[embassy_executor::task(pool_size = 4)]
async fn ball_edge_task(mut pin: Input<'static>, dir: usize) -> ! {
    loop {
        pin.wait_for_falling_edge().await;
        BALL_EDGES[dir].fetch_add(1, Ordering::Relaxed);
    }
}

/// Watches the click: low for [`CLICK_DEBOUNCE_MS`] is one click; then waits for the release.
#[cfg(not(feature = "lua-apps"))]
#[embassy_executor::task]
async fn click_task(mut pin: Input<'static>) -> ! {
    loop {
        pin.wait_for_falling_edge().await;
        Timer::after_millis(CLICK_DEBOUNCE_MS).await;
        if pin.is_low() {
            emit(InputEvent::Click);
            pin.wait_for_high().await;
            Timer::after_millis(CLICK_DEBOUNCE_MS).await;
        }
    }
}

/// Watches the trackball's click in an image with apps: low for [`CLICK_DEBOUNCE_MS`] is a press, high for as
/// long its end. This task runs above an app, whatever that does. It only says what the press means; the
/// UI task leaves or closes the app between two of its turns.
#[cfg(feature = "lua-apps")]
#[embassy_executor::task]
async fn press_task(mut pin: Input<'static>) -> ! {
    use super::apps;
    use super::ui_task::now_ms;
    loop {
        pin.wait_for_falling_edge().await;
        Timer::after_millis(CLICK_DEBOUNCE_MS).await;
        if pin.is_high() {
            continue;
        }
        let began = apps::sight();
        let (mut press, click) = Press::begin(began, now_ms());
        held(click, began.place);
        let up_ms = loop {
            if let Some(at) = press.next_ms() {
                let left = at.wrapping_sub(now_ms());
                // One that has passed is now.
                let left = if left > u32::MAX / 2 { 0 } else { left };
                let wait = embassy_time::Duration::from_millis(left.into());
                if embassy_time::with_timeout(wait, pin.wait_for_high())
                    .await
                    .is_err()
                {
                    held(press.held(apps::sight(), now_ms()), began.place);
                    continue;
                }
            } else {
                pin.wait_for_high().await;
            }
            let up = now_ms();
            // A contact that bounces has not let go: that would leave the app.
            Timer::after_millis(CLICK_DEBOUNCE_MS).await;
            if pin.is_high() {
                break up;
            }
        };
        let what = press.release(apps::sight(), up_ms);
        // The page about the held trackball goes with this, or the app does.
        let run = run_of(began.place).filter(|_| what == Some(Held::Leave));
        apps::ball(|b| b.up(run));
        apps::nudge();
        held(what, began.place);
    }
}

/// The app that is there, wherever it is.
#[cfg(feature = "lua-apps")]
fn run_of(place: Place) -> Option<em_ui::model::AppRun> {
    match place {
        Place::None => None,
        Place::Front { run, .. } | Place::Behind(run) => Some(run),
    }
}

/// Passes on what a press means that began with the app in `place`. Leaving goes with the release.
#[cfg(feature = "lua-apps")]
fn held(what: Option<Held>, place: Place) {
    use super::apps;
    match what {
        Some(Held::Click) => emit(InputEvent::Click),
        Some(Held::Notice { leaves }) => {
            if let Some(run) = run_of(place) {
                apps::ball(|b| b.notice(run, leaves));
                apps::nudge();
            }
        }
        Some(Held::Close) => apps::hold(),
        Some(Held::Leave) | None => {}
    }
}

/// The keyboard on the bus it shares.
#[cfg(feature = "lua-apps")]
struct OnBus<'a>(&'a mut I2c<'static, Blocking>);

#[cfg(feature = "lua-apps")]
impl Keyboard for OnBus<'_> {
    type Error = I2cError;

    fn write(&mut self, bytes: &[u8]) -> Result<(), I2cError> {
        self.0.write(KEYBOARD_ADDR, bytes)
    }

    fn read(&mut self, buf: &mut [u8]) -> Result<(), I2cError> {
        self.0.read(KEYBOARD_ADDR, buf)
    }
}

/// Reads the keyboard once: the bytes of the keys, 0 for none. The keys that close an app close it here.
#[cfg(feature = "lua-apps")]
fn read_keys(
    bus: &mut I2c<'static, Blocking>,
    keys: &mut CloseKeys,
    bytes: &mut [u8; 2],
) -> Result<(), I2cError> {
    // Not while the app is in the background: what is typed then is the UI's.
    let open = matches!(super::apps::sight().place, Place::Front { .. });
    let pressed = keys.poll(&mut OnBus(bus), open)?;
    #[cfg(feature = "lua-bench")]
    log_raw_mode(keys);
    if pressed.close {
        super::apps::hold_by_key();
    }
    *bytes = pressed.keys;
    Ok(())
}

/// Logs once whether the keyboard can say which keys are down. Never which ones are.
#[cfg(feature = "lua-bench")]
fn log_raw_mode(keys: &CloseKeys) {
    use crate::pure::close_keys::RawMode;
    use core::sync::atomic::AtomicBool;
    static LOGGED: AtomicBool = AtomicBool::new(false);
    let has = match keys.raw_mode() {
        RawMode::Unknown(_) => return,
        RawMode::Yes => true,
        RawMode::No => false,
    };
    if !LOGGED.swap(true, Ordering::Relaxed) {
        info!("input: keyboard raw mode (for Alt+Backspace): {has}");
    }
}

/// Polls the keyboard every [`POLL_MS`] (screen off: [`POLL_OFF_MS`]) and turns the trackball
/// edges into steps; sleeps and wakes the touch controller and turns the keyboard light off with
/// the screen.
#[embassy_executor::task]
async fn keyboard_task(mut bus: I2c<'static, Blocking>, touch_int: Input<'static>) -> ! {
    info!(
        "input: polling the keyboard at 0x{KEYBOARD_ADDR:02x} every {POLL_MS} ms ({POLL_OFF_MS} ms with the screen off), trackball {BALL_EDGES_PER_STEP} edges per step"
    );
    // The touch controller shares the bus: looked for (and re-probed while absent), then read on the same tick.
    let mut touch = Touch::new(touch_int, embassy_time::Instant::now().as_millis());
    let mut screen = ScreenEdges::new();
    let mut light = KbLightOff::default();
    let mut ball = BallSteps::default();
    let (mut ok, mut errors) = (false, 0u32);
    #[cfg(feature = "lua-apps")]
    let mut keys = CloseKeys::new();
    #[cfg(feature = "lua-apps")]
    let mut watch = BusWatch::default();
    loop {
        // Without a limit on the transfers it cannot be told.
        #[cfg(not(feature = "lua-apps"))]
        let stuck = false;
        #[cfg(feature = "lua-apps")]
        let stuck = watch.is_stuck();
        let on = super::screen_on();
        let now_ms = embassy_time::Instant::now().as_millis();
        let edge = screen.update(on);
        if edge == ScreenEdge::Off {
            debug!("input: screen off, polling every {POLL_OFF_MS} ms");
        }
        light.screen(edge, now_ms);
        if light.due(now_ms) {
            match bus.write(KEYBOARD_ADDR, &KB_LIGHT_OFF) {
                Ok(()) => light.done(),
                Err(e) => debug!("input: keyboard light off failed: {e:?}"),
            }
        }
        if stuck {
            // Both are caught up on when the bus works again.
        } else if on {
            touch.wake(now_ms);
        } else {
            touch.sleep(&mut bus, now_ms);
        }
        // A screen that comes on is seen at the next slow tick at the latest (the key that woke
        // it was read already).
        Timer::after_millis(poll_ms(on && !stuck)).await;
        // Two ways to read, so that images without apps stay as they were.
        #[cfg(not(feature = "lua-apps"))]
        let mut byte = [0u8; 1];
        #[cfg(not(feature = "lua-apps"))]
        let read = bus.read(KEYBOARD_ADDR, &mut byte);
        #[cfg(feature = "lua-apps")]
        let mut byte = [0u8; 2];
        #[cfg(feature = "lua-apps")]
        let read = read_keys(&mut bus, &mut keys, &mut byte);
        #[cfg(feature = "lua-apps")]
        watch.polled(matches!(read, Err(e) if !matches!(e, I2cError::AcknowledgeCheckFailed(_))));
        // Again, and not kept over the wait: images without apps stay as they were.
        #[cfg(not(feature = "lua-apps"))]
        let stuck = false;
        #[cfg(feature = "lua-apps")]
        let stuck = watch.is_stuck();
        match read {
            Ok(()) => {
                if !ok {
                    ok = true;
                    info!("input: keyboard answers");
                }
                if let Some(key) = Key::from_keyboard_byte(byte[0]) {
                    emit(InputEvent::Key(key));
                }
                // One that was typed while the firmware looked at the keys.
                #[cfg(feature = "lua-apps")]
                if let Some(key) = Key::from_keyboard_byte(byte[1]) {
                    emit(InputEvent::Key(key));
                }
            }
            Err(e) => {
                errors = errors.wrapping_add(1);
                // The first failure is worth seeing (no keyboard, or not powered yet); later ones
                // only at DEBUG.
                if errors == 1 {
                    warn!("input: keyboard read failed: {e:?}; retrying");
                } else {
                    debug!("input: keyboard read failed: {e:?}");
                }
            }
        }
        if !stuck && let Some(ev) = touch.poll(&mut bus, embassy_time::Instant::now().as_millis()) {
            touch::emit(ev).await;
        }
        #[cfg(feature = "lua-bench")]
        if let Some((x, y)) = BENCH_TAP.try_take() {
            tap(x, y).await;
        }
        let edges = core::array::from_fn(|i| BALL_EDGES[i].load(Ordering::Relaxed));
        let (dx, dy) = ball.update(edges, embassy_time::Instant::now().as_millis());
        if dx != 0 || dy != 0 {
            emit(InputEvent::Ball { dx, dy });
        }
    }
}

/// Since when the queue has had something in it, at most ([`super::ui_task::now_ms`]).
#[cfg(feature = "lua-apps")]
static WAITS_SINCE_MS: AtomicU32 = AtomicU32::new(0);

/// An input was put in the queue now. Whoever does that calls this, or the input may look older than it
/// is.
#[cfg(feature = "lua-apps")]
pub(super) fn made() {
    let before = WAITS_SINCE_MS.load(Ordering::Relaxed);
    let since = waits_since(before, super::ui_task::now_ms(), INPUT.len());
    WAITS_SINCE_MS.store(since, Ordering::Relaxed);
}

/// Since when the input that was just taken out of the queue has waited, at most.
#[cfg(feature = "lua-apps")]
pub(super) fn waits_since_ms() -> u32 {
    WAITS_SINCE_MS.load(Ordering::Relaxed)
}

/// `lua touch`: where to tap, as a finger does.
#[cfg(feature = "lua-bench")]
pub(super) static BENCH_TAP: embassy_sync::signal::Signal<CriticalSectionRawMutex, (u16, u16)> =
    embassy_sync::signal::Signal::new();

/// A tap that takes the way of a real one from here on.
#[cfg(feature = "lua-bench")]
async fn tap(x: u16, y: u16) {
    use crate::pure::touch::Phase;
    for phase in [Phase::Down, Phase::Move, Phase::Up] {
        if !em_radio::TX_LOCKED && super::apps::paused() {
            // Only the user's own hand may press "Send" where that sends something.
            return;
        }
        touch::emit(touch::TouchEvent { phase, x, y }).await;
        Timer::after_millis(50).await;
    }
}
