//! Automatic light sleep of the servers (feature `light-sleep`: the repeater, room server and
//! sensor images): the glue between the policy in [`crate::pure::power`] and esp-rtos.
//!
//! esp-rtos puts the chip into light sleep from its idle hook (until the next timer expiry),
//! unless an esp-hal wake lock is held. This module holds one lock for as long as the policy
//! gives a reason to stay awake, and drops it when there is none. The wake sources are the
//! timers of the mesh (they bound each sleep) and every GPIO that waits: the radio's DIO1 and the
//! user button. System time stays right across a sleep (esp-hal adds the time asleep to it).
//!
//! The USB-Serial-JTAG stops while the chip sleeps, and the host sees the device go away. The
//! driver holds two wake locks of its own for its whole life, which would forbid every sleep;
//! [`adopt_usb_locks`] gives them up and the policy keeps the chip awake while a host is on the
//! bus instead (a moving start-of-frame counter, sampled by [`tick`]).
//!
//! The radio service runs on its own interrupt executor, and the mesh loop calls [`on_step`]
//! after every step, so a frame in the air takes the lock at the step that queued it and drops it
//! at the step that follows its end. A sleep inside a frame would still be safe: DIO1 wakes the
//! chip at its end.

use core::cell::RefCell;
use core::sync::atomic::{AtomicBool, AtomicU8, Ordering};

use embassy_sync::blocking_mutex::CriticalSectionMutex;
use embassy_time::{Duration, Instant, Timer};
use esp_hal::gpio::{AnyPin, Input, InputConfig, Pull};
use esp_hal::rtc_cntl::WakeLock;

use log::warn;

use crate::pure::power::{Policy, Probe, RECHECK_MS, SleepMeter, UsbProbe, write_stats};

/// The sleep path is installed: [`init`] ran, which only [`crate::start_scheduler_for`] does, for a
/// role that sleeps. Every other function here does nothing until then, so a build with the
/// feature in another role (a companion under Bluetooth, the KISS modem) can never sleep.
static ACTIVE: AtomicBool = AtomicBool::new(false);

/// [`adopt_usb_locks`] has run.
static ADOPTED: AtomicBool = AtomicBool::new(false);

/// Ticks in a row that the policy allowed the sleep but a wake lock was still held (by a driver
/// that is not the policy's, see the module documentation).
static STUCK_TICKS: AtomicU8 = AtomicU8::new(0);

/// Everything the policy needs, behind one critical section.
struct State {
    policy: Policy,
    usb: UsbProbe,
    meter: SleepMeter,
    /// The policy's wake lock is held (one lock in the esp-hal count, whatever its holders).
    held: bool,
}

static STATE: CriticalSectionMutex<RefCell<State>> =
    CriticalSectionMutex::new(RefCell::new(State {
        policy: Policy::new(),
        usb: UsbProbe::new(),
        meter: SleepMeter::new(),
        held: false,
    }));

/// The monotonic time in milliseconds.
fn now_ms() -> u64 {
    Instant::now().as_millis()
}

/// Runs `f` on the state and then takes or drops the wake lock to match the policy.
fn with<R: Default>(f: impl FnOnce(&mut State) -> R) -> R {
    if !ACTIVE.load(Ordering::Acquire) {
        return R::default();
    }
    STATE.lock(|s| {
        let mut st = s.borrow_mut();
        let r = f(&mut st);
        let reasons = st.policy.reasons(now_ms());
        let want = !reasons.is_empty();
        if want != st.held {
            // Under the critical section, so the count never sees a release before its acquire.
            if want {
                WakeLock::acquire();
            } else {
                WakeLock::release();
            }
            st.held = want;
        }
        r
    })
}

/// Before the scheduler starts: the awake window opens (boot) and the lock is taken, so the chip
/// cannot sleep before the first step has told the policy anything.
pub fn init() {
    ACTIVE.store(true, Ordering::Release);
    with(|st| st.policy.open_window(now_ms()));
}

/// Gives up the two wake locks the USB-Serial-JTAG driver took (one for its receive half, one
/// for its transmit half). Call once, right after the driver was created.
///
/// The driver would otherwise hold them until it is dropped, which it never is: both halves live
/// in the link task, which never returns. The policy holds the chip awake while a host is on the
/// bus instead. Were a half ever dropped, its lock would be released a second time and the
/// esp-hal count would wrap, which keeps the chip awake for good: a safe failure.
///
/// Does nothing unless the sleep path is installed (otherwise the driver's locks are what keeps the
/// chip awake), and only the first time. The count of two is esp-hal's: `UsbSerialJtag::new`
/// creates one lock for the receive half and one for the transmit half (`Cargo.toml` pins
/// esp-hal to `=1.2.2`; re-read `usb_serial_jtag.rs` before moving the pin). [`tick`] warns if a
/// lock is still held when the policy allows the sleep.
pub fn adopt_usb_locks() {
    if ACTIVE.load(Ordering::Acquire) && !ADOPTED.swap(true, Ordering::AcqRel) {
        WakeLock::release();
        WakeLock::release();
    }
}

/// After every mesh step: `powersaving` as stored, and whether the radio is busy.
pub fn on_step(enabled: bool, radio_busy: bool) {
    with(|st| {
        st.policy.set_enabled(enabled);
        st.policy.set_radio_busy(radio_busy);
    });
}

/// Maintenance is under way (the OTA mode of this boot, or a halt): no sleep while it lasts.
pub fn set_maintenance(on: bool) {
    with(|st| st.policy.set_maintenance(on));
}

/// `powersaving on|off` from the CLI, at once.
pub fn set_enabled(on: bool) {
    with(|st| st.policy.set_enabled(on));
}

/// A person is at the node (a button press, a byte typed on the USB console): the awake window
/// opens again.
pub fn note_activity() {
    with(|st| st.policy.open_window(now_ms()));
}

/// Seconds the awake window has left.
pub fn window_remaining_s() -> u32 {
    STATE.lock(|s| s.borrow().policy.window_remaining_s(now_ms()))
}

/// The periodic check (the board task, every few seconds): samples the USB bus and the time
/// asleep, and re-evaluates the policy, which ends the awake window when it runs out.
///
/// A start-of-frame counter that has not moved since the last tick may only have frozen with the
/// chip asleep, so the node stays awake for [`RECHECK_MS`] and samples again before it takes the
/// host to be gone.
pub fn tick() {
    if !ACTIVE.load(Ordering::Acquire) {
        return;
    }
    let mut probe = STATE.lock(|s| s.borrow_mut().usb.sample(crate::chip::wired::sof_frame()));
    if probe == Probe::Recheck {
        embassy_time::block_for(Duration::from_millis(RECHECK_MS));
        probe = STATE.lock(|s| s.borrow_mut().usb.sample(crate::chip::wired::sof_frame()));
    }
    let cycles = xtensa_lx::timer::get_cycle_count();
    let mhz = esp_hal::clock::cpu_clock().as_mhz();
    let allowed = with(|st| {
        st.policy.set_usb_host(probe != Probe::Absent);
        st.meter.sample(Instant::now().as_micros(), cycles, mhz);
        st.policy.may_sleep(now_ms())
    });
    // The policy is free but a lock is still held: another driver keeps the chip awake.
    if allowed && WakeLock::is_active() {
        if STUCK_TICKS.fetch_add(1, Ordering::Relaxed) == 2 {
            warn!("light sleep: allowed, but a wake lock of another driver is held");
        }
    } else {
        STUCK_TICKS.store(0, Ordering::Relaxed);
    }
}

/// `get pm`: writes the reply.
pub fn write_pm(out: &mut dyn core::fmt::Write) -> bool {
    STATE.lock(|s| {
        let st = s.borrow();
        write_stats(
            out,
            st.policy.enabled(),
            &st.meter,
            st.policy.window_remaining_s(now_ms()),
        )
        .is_ok()
    })
}

/// The user button (a pulled-up input that a press pulls low): each press opens the awake window
/// again. The pin waits on its level, so a press also ends a light sleep.
#[embassy_executor::task]
pub async fn button_task(pin: AnyPin<'static>) -> ! {
    let mut button = Input::new(pin, InputConfig::default().with_pull(Pull::Up));
    loop {
        button.wait_for_low().await;
        note_activity();
        // Debounce, wait for the release (a held button must not spin), debounce again.
        Timer::after_millis(50).await;
        button.wait_for_high().await;
        Timer::after_millis(50).await;
    }
}
