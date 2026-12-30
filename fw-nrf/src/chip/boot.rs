//! Reset reasons, the panic marker, the panic and fault handlers, and the halts.
//!
//! Shared by every chip: the registers sit behind `chip::soc`.
//!
//! Every boot first writes an "unclean boot" marker (count of unclean boots in a row, carried
//! from the previous marker) into the chip's marker register (`GPREGRET2` on the nRF52); [`mark_healthy`] clears it once the mesh has run
//! well for a while, and our own resets ([`reboot`], DFU, power off) clear it before resetting.
//! So a reset that leaves nothing of its own (watchdog, lockup, a hang at boot) still counts, a
//! clean run resets the count, and a deliberate reboot is never counted. Nor is a power loss or a
//! brown-out, which clears RESETREAS and the marker register: a marker found only in the RAM copy,
//! which can survive a short dip, does not count then. A marker still in the register does, even
//! with RESETREAS clear: something else, such as a bootloader, cleared that (the Adafruit
//! bootloaders we know leave it for the app). The Adafruit bootloader
//! uses only `GPREGRET` (DFU magic, and `GPREGRET2` is not touched by it).
//!
//! A panic cannot be printed (USB needs the executor), so the handler records its source and the
//! run of consecutive panics in `GPREGRET2`, stores the best estimate of the wall clock in the
//! retained block and resets. The next boot labels the reset reason with it, and after
//! [`FAULT_CONSOLE_AFTER_PANICS`] panics in a row runs the fault console instead of the mesh.
//!
//! A bootloader request (UF2 drive, BLE OTA) is written only by the reboot functions here; a
//! stale request is cleared at every boot, as ZephCore's `clearBootloaderMagic`.

use core::fmt::{self, Write};
use core::panic::PanicInfo;
use core::sync::atomic::{AtomicU8, Ordering};

use cortex_m_rt::{ExceptionFrame, exception};

use super::{BootRequest, mpu_guard, retained, soc};
use crate::board::WakePin;
use crate::pure::panic_mark::{MAX_COUNT, PanicMark, PanicSource};

/// Run the fault console instead of the mesh after this many panics in a row, in an image without
/// an extension ([`em_app::fault::panic_limit`] has the limit of every image).
pub const FAULT_CONSOLE_AFTER_PANICS: u8 = em_app::fault::PANIC_LIMIT;

// The marker must be able to count to the highest limit.
const _: () = assert!(em_app::fault::panic_limit(true) <= MAX_COUNT);

/// Consecutive panics carried into this boot (read by the panic handler).
static CONSECUTIVE_PANICS: AtomicU8 = AtomicU8::new(0);

/// What the previous run left behind.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ResetInfo {
    /// Raw RESETREAS bits of the chip (cleared after reading).
    pub reason: u32,
    /// The panic recorded by the previous run, if any.
    pub panic: Option<PanicMark>,
    /// Unclean boots in a row carried into this boot (0 after a deliberate reset).
    pub carried: u8,
    /// The node was hibernating on a low battery, or went down to (the retained RAM's mark).
    #[cfg(feature = "low-battery")]
    pub hibernating: bool,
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

/// Reads and clears RESETREAS and the panic marker, and clears a stale bootloader request.
pub fn take_reset_info() -> ResetInfo {
    let reason = soc::take_resetreas();

    // A watchdog reset clears `GPREGRET2` (measured on the Heltec T1), so fall back to the copy
    // kept in the retained RAM, which survives it. It can survive a short power dip too, which
    // clears the register: `carried_from` does not carry it across one.
    #[cfg(feature = "low-battery")]
    let hibernating = retained::load_hibernating();
    let register = PanicMark::decode(soc::marker_read());
    let ram = retained::load_mark().and_then(PanicMark::decode);
    let panic = register.or(ram);
    let carried = PanicMark::carried_from(soc::RESET_CLASSES, reason, register, ram);
    CONSECUTIVE_PANICS.store(carried, Ordering::Relaxed);
    // This boot is unclean until `mark_healthy`; a panic or fault overwrites it with its source.
    write_marker(PanicMark::boot(carried).encode());

    // As ZephCore's clearBootloaderMagic(): a stale UF2 or OTA request must not survive.
    soc::clear_boot_request();

    ResetInfo {
        reason,
        panic,
        carried,
        #[cfg(feature = "low-battery")]
        hibernating,
    }
}

/// The run has been healthy for long enough: forget the unclean boots, so a panic much later
/// counts as the first of a new run.
pub fn mark_healthy() {
    CONSECUTIVE_PANICS.store(0, Ordering::Relaxed);
    clear_marker();
}

/// Clears the unclean-boot marker before a reset we asked for.
fn clear_marker() {
    write_marker(0);
}

/// Writes the marker byte to the chip's marker register and to its copy in the retained RAM.
fn write_marker(raw: u8) {
    soc::marker_write(raw);
    retained::store_mark(raw);
}

/// Resets the chip into this firmware.
pub fn reboot() -> ! {
    retained::store_estimate();
    clear_marker();
    cortex_m::peripheral::SCB::sys_reset()
}

/// Resets into this firmware, whose boot check then waits for the battery.
#[cfg(feature = "low-battery")]
pub fn reboot_to_hibernate() -> ! {
    retained::store_estimate();
    clear_marker();
    retained::store_hibernating();
    cortex_m::peripheral::SCB::sys_reset()
}

/// Resets into the bootloader (the nRF52's UF2 drive appears; a chip without one just reboots).
pub fn reboot_to_bootloader() -> ! {
    retained::store_estimate();
    clear_marker();
    soc::arm_boot_request(BootRequest::Uf2);
    cortex_m::peripheral::SCB::sys_reset()
}

/// Resets into the Adafruit bootloader's BLE OTA DFU mode.
pub fn reboot_to_ota() -> ! {
    retained::store_estimate();
    clear_marker();
    soc::arm_boot_request(BootRequest::BleOta);
    cortex_m::peripheral::SCB::sys_reset()
}

/// Waits up to `max_ms` for the wake pin to be released (to leave its active level), feeding the watchdog. Entering
/// System OFF with the button still down would wake the chip at once (DETECT is already asserted),
/// as ZephCore's power-off notes. Call before [`system_off`], with the executor blocked.
pub fn wait_released(w: WakePin, max_ms: u32) {
    let mut waited = 0;
    while waited < max_ms && soc::pin_is_low(w.port, w.pin) != w.active_high {
        super::wdt::kick();
        embassy_time::block_for(embassy_time::Duration::from_millis(10));
        waited += 10;
    }
    // Let the contact settle: a release bounce looks like another press.
    embassy_time::block_for(embassy_time::Duration::from_millis(50));
}

/// Enters System OFF; only a reset or the `wake` pin going to its active level gets out (the chip then
/// resets): low for an active-low pin, high for an active-high one (`WakePin::active_high`).
pub fn system_off(wake: Option<WakePin>) -> ! {
    retained::store_estimate();
    clear_marker();
    cortex_m::interrupt::disable();
    soc::system_off(wake)
}

/// Collects the first bytes of the panic message to classify it.
struct Prefix {
    buf: [u8; 32],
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

/// Records the marker and the clock, then resets. Shared by the panic and fault handlers and by
/// the fault sites that must keep their label under `panic=immediate-abort` (the MPSL
/// assert, the SDC fault, a failed bond erase, a failed entropy source); takes no locks and
/// allocates nothing. Wipes nothing itself: the live stack at the abort is overwritten by the
/// next boot's `paint-stack` fill of the whole stack, which the cortex-m-rt reset handler runs
/// before `main` (the `.em_retained` block lies outside the stack and is untouched).
///
/// If this image's runtime is not live (`mpu_guard::runtime_live`: the probe-rs flash loader's
/// final breakpoint escalates to a HardFault that enters the freshly written image before its
/// startup zeroed `.bss`) the statics read below are leftovers: it writes neither the
/// marker nor the clock and just resets.
pub fn record_and_reset(source: PanicSource) -> ! {
    cortex_m::interrupt::disable();
    if !mpu_guard::runtime_live() {
        cortex_m::peripheral::SCB::sys_reset()
    }
    #[cfg(feature = "rtt")]
    super::rtt::panic_cause(source.label());
    let mark = PanicMark::next(source, CONSECUTIVE_PANICS.load(Ordering::Relaxed));
    write_marker(mark.encode());
    retained::store_estimate();
    cortex_m::peripheral::SCB::sys_reset()
}

/// Called by the vendored `nrf-mpsl` and `nrf-sdc` (feature `fault-hook`) from their assert and
/// fault handlers, in place of a panic whose message would be gone under immediate-abort.
/// `kind` is [`crate::pure::panic_mark::HOOK_MPSL`] or `HOOK_SDC`.
#[unsafe(no_mangle)]
pub extern "Rust" fn embermesh_fault_hook(kind: u8) -> ! {
    record_and_reset(PanicSource::from_hook_kind(kind))
}

// With `panic=immediate-abort` (release builds) a panic is a `udf` trap: an undefined-instruction
// UsageFault, which is not enabled and so escalates to HardFault, and the handler below marks it
// `Fault`. This handler then only serves the debug profile, which keeps the panic message.
#[panic_handler]
fn panic(info: &PanicInfo<'_>) -> ! {
    // The message and location, for the RTT reader (the next boot logs only the source).
    #[cfg(feature = "rtt")]
    if mpu_guard::runtime_live() {
        rtt_panic_message(info);
    }
    let mut prefix = Prefix {
        buf: [0; 32],
        len: 0,
    };
    let _ = write!(prefix, "{}", info.message());
    record_and_reset(PanicSource::classify(&prefix.buf[..prefix.len]))
}

/// Writes a panic's message and location to RTT.
#[cfg(feature = "rtt")]
fn rtt_panic_message(info: &PanicInfo<'_>) {
    use rtt_target::rprint;
    rprint!("\r\npanic: {}", info.message());
    if let Some(l) = info.location() {
        rprint!(" at {}:{}", l.file(), l.line());
    }
    rprint!("\r\n");
}

// Faults, including the stack guard's MPU violation (it escalates to HardFault; a fault while
// stacking an overflowed stack locks the core up instead, which the next boot reads as the
// LOCKUP reset reason).
#[exception]
unsafe fn HardFault(frame: &ExceptionFrame) -> ! {
    #[cfg(feature = "rtt")]
    if mpu_guard::runtime_live() {
        super::rtt::fault_frame(frame.pc(), frame.lr());
    }
    #[cfg(not(feature = "rtt"))]
    let _ = frame;
    record_and_reset(PanicSource::Fault)
}
