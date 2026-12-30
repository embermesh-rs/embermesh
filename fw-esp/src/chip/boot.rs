//! Reset reasons, the panic marker, the panic handler and the halts (the names of the nRF
//! firmware's `chip/boot.rs`).
//!
//! Every boot writes an "unclean boot" marker (the count of unclean boots in a row, carried from
//! the previous marker) into the retained block in RTC fast memory; [`mark_healthy`] clears it
//! once the mesh has run well for a while, and our own resets ([`reboot`], download mode, deep
//! sleep) clear it before resetting. So a reset that leaves nothing of its own (a watchdog, a hang
//! at boot) still counts, a clean run resets the count, and a deliberate reboot is never counted.
//!
//! A panic records its source and the run of consecutive panics there, stores the best estimate
//! of the wall clock and resets; it prints nothing on the USB port. CPU exceptions reach the same
//! path: esp-hal's and xtensa-lx-rt's exception handlers report them as panics, which the handler
//! here recognises and records as [`PanicSource::Fault`]. After [`FAULT_CONSOLE_AFTER_PANICS`]
//! unclean boots in a row the fault console runs instead of the mesh.

use core::fmt::{self, Write};
use core::panic::PanicInfo;
use core::sync::atomic::{AtomicBool, AtomicU8, Ordering};

use embassy_sync::blocking_mutex::CriticalSectionMutex;
use esp_hal::delay::Delay;
use esp_hal::gpio::{AnyPin, Event, Input, InputConfig, Pull, WakeupConfig};
use esp_hal::peripherals::LPWR;
use esp_hal::rtc_cntl::WakeupSource;
use esp_hal::rtc_cntl::sleep::{LowPower, RtcSleepConfig};

use super::retained;
use crate::pure::esp_reset::{ESP32S3_CLASSES, is_cpu_exception, reason_bit};
use crate::pure::panic_mark::{MAX_COUNT, PanicMark, PanicSource};

/// Run the fault console instead of the mesh after this many unclean boots in a row, in an image without
/// an extension ([`em_app::fault::panic_limit`] has the limit of every image).
pub const FAULT_CONSOLE_AFTER_PANICS: u8 = em_app::fault::PANIC_LIMIT;

// The marker must be able to count to the highest limit.
const _: () = assert!(em_app::fault::panic_limit(true) <= MAX_COUNT);

/// How long [`deep_sleep`] waits for the wake button to be released before it sleeps anyway.
const RELEASE_WAIT_MS: u32 = 5_000;
/// Settle time after the release: a release bounce looks like another press.
const RELEASE_SETTLE_MS: u32 = 50;
/// The backstop timer of a deep sleep with no wake pin. esp-hal refuses a deep sleep without any
/// wake source; a year is "until reset" in practice.
const NO_WAKE_BACKSTOP_SECS: u64 = 365 * 86_400;

/// Consecutive panics carried into this boot (read by the panic handler).
static CONSECUTIVE_PANICS: AtomicU8 = AtomicU8::new(0);
/// Set once [`take_reset_info`] has read the previous run's marker. Before that, a panic must not
/// overwrite the marker (it would lose the carried count) and just resets.
static RUNTIME_LIVE: AtomicBool = AtomicBool::new(false);
/// Set by the first panic: a panic inside the panic path resets at once.
static PANICKING: AtomicBool = AtomicBool::new(false);

/// What the previous run left behind.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ResetInfo {
    /// `1 << SocResetReason` of the last reset (0 if the chip reported none).
    pub reason: u32,
    /// The panic recorded by the previous run, if any.
    pub panic: Option<PanicMark>,
    /// Unclean boots in a row carried into this boot (0 after a deliberate reset).
    pub carried: u8,
}

impl ResetInfo {
    /// Consecutive unclean boots (panics, or resets with no marker) including the previous run's.
    pub fn consecutive_panics(&self) -> u8 {
        self.carried
    }

    /// Whether a node without an extension should run the fault console instead of the mesh.
    pub fn needs_fault_console(&self) -> bool {
        self.consecutive_panics() >= FAULT_CONSOLE_AFTER_PANICS
    }
}

/// Reads the reset reason and the panic marker, and writes this boot's unclean marker. Call once,
/// right after `esp_hal::init`.
pub fn take_reset_info() -> ResetInfo {
    let reason = esp_hal::system::reset_reason().map_or(0, |r| reason_bit(r as u32));
    let panic = retained::load_mark().and_then(PanicMark::decode);
    let carried = PanicMark::carried_for(ESP32S3_CLASSES, reason, panic);
    CONSECUTIVE_PANICS.store(carried, Ordering::Relaxed);
    // This boot is unclean until `mark_healthy`; a panic overwrites it with its source.
    retained::store_mark(PanicMark::boot(carried).encode());
    RUNTIME_LIVE.store(true, Ordering::Release);
    ResetInfo {
        reason,
        panic,
        carried,
    }
}

/// The run has been healthy for long enough: forget the unclean boots, so a panic much later
/// counts as the first of a new run, and confirm a new OTA image (`otadata` state `Valid`), so
/// the boot check no longer reverts it.
pub fn mark_healthy() {
    CONSECUTIVE_PANICS.store(0, Ordering::Relaxed);
    retained::store_mark(0);
    match super::ota::confirm_running() {
        // No OTA layout (a board or table without OTA, or the flash not installed): nothing to
        // confirm.
        Ok(()) | Err(super::ota::OtaError::NoOtaLayout) => {}
        Err(e) => log::warn!("ota: running image not confirmed: {e}"),
    }
}

/// Stores the clock estimate and clears the marker before a reset we asked for.
fn prepare_deliberate_reset() {
    retained::store_estimate();
    retained::store_mark(0);
}

/// Resets the chip into this firmware (clears the marker first, so it is not counted).
pub fn reboot() -> ! {
    prepare_deliberate_reset();
    esp_hal::system::software_reset()
}

/// Resets into the ROM download mode, where espflash finds the ROM loader on the
/// USB-Serial-JTAG without a BOOT button.
///
/// Sets `RTC_CNTL_OPTION1.FORCE_DOWNLOAD_BOOT` (in the RTC domain, so the software reset keeps it)
/// and hands the internal USB PHY back to the USB-Serial-JTAG (`SW_HW_USB_PHY_SEL` and
/// `SW_USB_PHY_SEL` cleared; this firmware never moves it, so that is the state it already has),
/// as ZephCore and Arduino-ESP32 do.
///
/// The ROM does not clear the request: every reset short of a power-on (including the
/// USB-Serial-JTAG reset a flashing tool sends) boots the ROM loader again, until the tool clears
/// the bit. esptool does in its hard reset; espflash 4.7 does not (measured), so after
/// `espflash flash` the node waits in the ROM loader until it is unplugged or the bit is cleared
/// (`esptool --before no-reset write-mem 0x6000812c 0 1`, then a reset). This firmware cannot clear
/// it itself, as it never runs while the bit is set. `cargo xtask flash` clears it after flashing.
///
/// So a remote `start dfu` leaves the node in the ROM loader until something clears the bit: a
/// press of EN/RESET or a power cycle (both a chip reset that clears the RTC domain), or a
/// flashing tool. This is the same as on ZephCore and on the nRF boards, whose UF2 bootloader
/// also waits for a physical reset.
pub fn reboot_to_bootloader() -> ! {
    prepare_deliberate_reset();
    let rtc = LPWR::regs();
    rtc.option1()
        .modify(|_, w| w.force_download_boot().set_bit());
    rtc.usb_conf().modify(|_, w| {
        w.sw_hw_usb_phy_sel().clear_bit();
        w.sw_usb_phy_sel().clear_bit()
    });
    esp_hal::system::software_reset()
}

/// Records `src` as the cause in the marker, stores the clock estimate and resets, with
/// interrupts off. Takes no locks and allocates nothing. Before [`take_reset_info`] has run (a
/// panic inside `esp_hal::init`) it writes nothing and just resets, so the previous run's marker
/// is still read by the next boot.
pub fn record_and_reset(src: PanicSource) -> ! {
    CriticalSectionMutex::new(()).lock(|_| {
        if RUNTIME_LIVE.load(Ordering::Acquire) {
            let mark = PanicMark::next(src, CONSECUTIVE_PANICS.load(Ordering::Relaxed));
            retained::store_mark(mark.encode());
            retained::store_estimate();
        }
        esp_hal::system::software_reset()
    })
}

/// Deep sleep: wakes when GPIO `wake` (an RTC GPIO, pulled up) goes low, or only by reset without
/// one. The marker is cleared first, so the wake is not counted as unclean.
///
/// With a wake pin it first waits up to 5 s for the pin to be released (sleeping with the button
/// still down would wake the chip at once), then arms the pin for a low level on a low-power
/// path. esp-hal assigns a single pin to `ext1` ("any low"), which wakes the same way as `ext0`
/// and lets the RTC peripherals power down. Without a wake pin a one-year timer is the only wake
/// source, as esp-hal does not enter deep sleep with none. Interrupts are off from the arming on,
/// so no handler can disarm the pin before the sleep. A wake resets the chip (reset reason
/// `LOWPOWER`).
#[allow(unsafe_code)] // Takes the LPWR peripheral and the wake pin back, see the SAFETY comment.
pub fn deep_sleep(wake: Option<u8>) -> ! {
    prepare_deliberate_reset();
    CriticalSectionMutex::new(()).lock(|_| {
        // SAFETY: this is the last code the firmware runs: the thread executor is blocked in the
        // halt that called here, and interrupts are off for the rest of the function, so no
        // other driver of the low-power controller or of the wake pin runs again. The firmware
        // keeps no driver on LPWR (`ChipParts::lpwr` is never handed to one), and the board's
        // driver of the wake pin, if any, is never used after this point.
        let (lpwr, pin) = unsafe { (LPWR::steal(), wake.map(|n| AnyPin::steal(n))) };
        let mut lp = LowPower::new(lpwr);
        let armed = pin.and_then(arm_wake_pin);
        if armed.is_none() {
            let deadline = esp_hal::time::Instant::now()
                + esp_hal::time::Duration::from_secs(NO_WAKE_BACKSTOP_SECS);
            lp.set_wakeup_deadline(deadline);
        }
        lp.sleep_deep(RtcSleepConfig::deep())
    })
}

/// Deep sleep for `secs` seconds, for a node that hibernates on a low battery. The timer is always
/// armed, so no state of the wake button can keep the node asleep. GPIO `wake` (as in
/// [`deep_sleep`]) wakes it earlier; a button that is down right now is not armed, as it would end
/// the sleep at once, every time.
///
/// A new OTA image is not confirmed by this. The clock estimate is stored as before any reset; it
/// does not know how long the sleep lasts.
#[allow(unsafe_code)] // Takes the LPWR peripheral and the wake pin back, see the SAFETY comment.
pub fn deep_sleep_for(secs: u32, wake: Option<u8>) -> ! {
    prepare_deliberate_reset();
    CriticalSectionMutex::new(()).lock(|_| {
        // SAFETY: as in `deep_sleep`. This is the last code the firmware runs: it is called in the
        // boot, before the radio executor runs, on the thread executor, which never gets control
        // back, and interrupts are off for the rest of the function. No driver has LPWR but the
        // idle hook of the light sleep, which only runs when no task does. The board's driver of
        // the wake pin (the button task) has not been started.
        let (lpwr, pin) = unsafe { (LPWR::steal(), wake.map(|n| AnyPin::steal(n))) };
        let mut lp = LowPower::new(lpwr);
        let _armed = pin.and_then(|pin| {
            let input = wake_input(pin);
            Delay::new().delay_millis(RELEASE_SETTLE_MS);
            if input.is_low() { None } else { arm(input) }
        });
        let deadline =
            esp_hal::time::Instant::now() + esp_hal::time::Duration::from_secs(u64::from(secs));
        lp.set_wakeup_deadline(deadline);
        lp.sleep_deep(RtcSleepConfig::deep())
    })
}

/// Whether something other than the timer (the wake button) ended the deep sleep before this boot.
/// False after any other reset. Call it at boot, before the first light sleep.
pub fn woken_by_button() -> bool {
    esp_hal::system::wakeup_cause()
        .iter()
        .any(|s| s != WakeupSource::Timer)
}

/// `pin` as an input with its pull-up on.
fn wake_input(pin: AnyPin<'static>) -> Input<'static> {
    Input::new(pin, InputConfig::default().with_pull(Pull::Up))
}

/// Configures `pin` as the pulled-up, active-low wake input: waits for it to be released, then
/// arms it ([`arm`]).
fn arm_wake_pin(pin: AnyPin<'static>) -> Option<Input<'static>> {
    let input = wake_input(pin);
    let delay = Delay::new();
    let mut waited = 0;
    while waited < RELEASE_WAIT_MS && input.is_low() {
        delay.delay_millis(10);
        waited += 10;
    }
    delay.delay_millis(RELEASE_SETTLE_MS);
    arm(input)
}

/// Arms a low level of `input` on its low-power path. `None` if the pin has no low-power path (not
/// an RTC GPIO), so only the timer wakes the chip.
fn arm(mut input: Input<'static>) -> Option<Input<'static>> {
    input
        .apply_wakeup_config(&WakeupConfig::default().with_low_power_path(true))
        .ok()?;
    input.listen(Event::LowLevel);
    Some(input)
}

/// Collects the first bytes of the panic message to classify it.
struct Prefix {
    buf: [u8; 48],
    len: usize,
}

impl Write for Prefix {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        let n = s.len().min(self.buf.len() - self.len);
        self.buf[self.len..self.len + n].copy_from_slice(&s.as_bytes()[..n]);
        self.len += n;
        Ok(())
    }
}

// Classify, store the clock estimate, write the marker, software reset. Prints nothing. CPU
// exceptions arrive here as panics from the runtime's exception handlers and are marked `Fault`.
#[panic_handler]
fn panic(info: &PanicInfo<'_>) -> ! {
    if PANICKING.swap(true, Ordering::Relaxed) {
        // A panic while handling a panic: the marker of the first one may be half written; the
        // next boot still counts the unclean reset through the boot marker.
        esp_hal::system::software_reset()
    }
    let mut prefix = Prefix {
        buf: [0; 48],
        len: 0,
    };
    let _ = write!(prefix, "{}", info.message());
    let message = &prefix.buf[..prefix.len];
    let source = if is_cpu_exception(message) {
        PanicSource::Fault
    } else {
        PanicSource::classify(message)
    };
    record_and_reset(source)
}
