//! MCU temperature through MPSL (`mpsl_temperature_get() / 4`). MPSL owns the TEMP peripheral.

use core::sync::atomic::{AtomicBool, Ordering};

use nrf_sdc::mpsl::raw::mpsl_temperature_get;

/// Set once MPSL is initialised; the call is meaningless before.
static MPSL_UP: AtomicBool = AtomicBool::new(false);

/// Records that MPSL is initialised.
pub fn mpsl_is_up() {
    MPSL_UP.store(true, Ordering::Release);
}

/// The MCU temperature in degrees Celsius (quarter-degree resolution), or `None` before MPSL is
/// initialised.
///
/// Call from thread mode.
#[allow(unsafe_code)] // FFI to MPSL, see the SAFETY comment.
pub fn mcu_temperature_c() -> Option<f32> {
    if !MPSL_UP.load(Ordering::Acquire) {
        return None;
    }
    // SAFETY: `mpsl_temperature_get` has no preconditions beyond MPSL being initialised, which
    // `MPSL_UP` guarantees (it is set after `mpsl_init` succeeded and MPSL is never
    // uninitialised). It owns the TEMP peripheral, so nothing else uses it, and it is called
    // from thread mode only (`NrfBoard` is used by the mesh task), as the MPSL docs require for
    // non-ISR-safe calls.
    let raw = unsafe { mpsl_temperature_get() };
    Some(raw as f32 / 4.0)
}
