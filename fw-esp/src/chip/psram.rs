//! The PSRAM as the first heap region (feature `psram`), in the mode the board's spec names
//! (`BoardSpec::psram`): octal on the XIAO ESP32-S3, the RAK3112, the T-Deck and the Heltec V4-R8,
//! quad on the Heltec V4, none on the Heltec V3.
//!
//! [`add_heap`] runs at boot right after the HAL init, before anything allocates and before the
//! internal heap regions are added. esp-alloc serves a plain allocation (MbedTLS's `calloc`,
//! `Vec`, `Box`) from the first region with room, so with the PSRAM first the broker sessions'
//! TLS state and buffers go there. esp-radio's internal-capability allocations and esp-rtos's
//! thread stacks ask for internal memory and skip it.
//!
//! Buffers that reach the flash must stay internal: the cache, through which the PSRAM is read,
//! is off during a flash erase or write. `chip::flash` copies every page through a stack buffer
//! for that reason.
//!
//! A board without PSRAM, or one whose PSRAM the driver does not detect, maps none: the heap is
//! internal only and [`psram_bytes`] is 0, which lowers the broker slot cap. A board whose spec
//! says it has none is never probed: the octal mode's set-up drives GPIO33 to GPIO37, which are
//! other lines on the boards without octal PSRAM. The driver's `Auto` mode, which tries octal
//! first, is never used for the same reason.

use core::sync::atomic::{AtomicUsize, Ordering};

/// Bytes of PSRAM in the heap (0 without PSRAM or before [`add_heap`]).
static PSRAM_BYTES: AtomicUsize = AtomicUsize::new(0);

/// Bytes of PSRAM added to the heap at boot; 0 when there is none.
pub fn psram_bytes() -> usize {
    PSRAM_BYTES.load(Ordering::Relaxed)
}

/// Whether the PSRAM is in the heap.
pub fn psram_present() -> bool {
    psram_bytes() > 0
}

/// Maps the PSRAM in `mode` (quad or octal, never `Auto`: the caller picks it from the board's
/// spec, and calls this only on a board with PSRAM) and adds it to the heap as an external
/// region. Returns its size, 0 when none was detected. Call once, before any allocation and
/// before the internal regions are added. Inlined so that an image links only its board's mode.
#[cfg(feature = "psram")]
#[allow(unsafe_code)] // Adds the mapped PSRAM to the allocator, see the SAFETY comment.
#[inline(always)]
pub(crate) fn add_heap(
    psram: esp_hal::peripherals::PSRAM<'static>,
    mode: esp_hal::psram::PsramMode,
) -> usize {
    use esp_alloc::{HeapRegion, MemoryCapability};
    use esp_hal::psram::{Psram, PsramConfig};

    if psram_present() {
        return psram_bytes();
    }
    let driver = Psram::new(
        psram,
        PsramConfig {
            mode,
            ..PsramConfig::default()
        },
    );
    // `Psram` has no `Drop`: the mapping stays after the driver goes out of scope.
    let (start, size) = driver.raw_parts();
    if size == 0 {
        return 0;
    }
    // SAFETY: `start..start + size` is the PSRAM range the driver just mapped into the data
    // bus. Nothing else uses it (no other code maps or addresses PSRAM), it is added once (the
    // check above), and the mapping is never undone, so the region stays valid for the whole run.
    unsafe {
        esp_alloc::HEAP.add_region(HeapRegion::new(
            start,
            size,
            MemoryCapability::External.into(),
        ));
    }
    PSRAM_BYTES.store(size, Ordering::Relaxed);
    size
}
