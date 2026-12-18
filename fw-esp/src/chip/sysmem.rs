//! Memory facts of the running image for the T-Deck's System info (feature `tdeck-ui`): the
//! static RAM from the linker's symbols, and the main stack's high-water mark.
//!
//! # Static RAM
//!
//! [`static_ram`] is `.data` plus `.bss` minus the heap arrays that sit in `.bss`. The role's
//! extra internal heap is a `static` array that `esp_alloc::heap_allocator!` makes, so the
//! linker counts it in `.bss`, and the System info's heap rows report it as well. The boot
//! records its size ([`begin_bss_heap`], [`end_bss_heap`], called around that macro) and the
//! figure leaves it out (the T-Deck adds no such array: the measure is then 0). The 64 KiB of reclaimed bootloader RAM is a heap region too, but it
//! lies in `.dram2_uninit`, outside `.data` and `.bss`, so there is nothing to take off for it.
//! The PSRAM heap is not in the chip's RAM at all.
//!
//! # The stack
//!
//! [`paint_stack`] runs once, first thing in `early_init`: it fills the part of the main stack
//! that lies below the current frame with a known word. [`main_stack`] later scans up from the
//! stack's low end for the first word that is no longer that word; what lies below it was never
//! used. The scan reads only, with atomic loads, and only the painted words.
//!
//! The main stack is the one the chip starts on (`_stack_end_cpu0`..`_stack_start_cpu0` of
//! esp-hal's linker script). esp-rtos 0.4 runs the main executor, every embassy task on it and
//! its idle hook on this stack, so one mark covers them all. The other stacks (the BLE and WiFi
//! controller threads esp-radio creates) are allocated by esp-rtos inside its private task
//! records, which have no public accessor, and they do not exist at `early_init` to be painted.
//! The radio's interrupt executor runs on whichever stack it interrupts. None of them is
//! measured.
//!
//! esp-hal puts a guard word at `__stack_chk_guard`, watched by a data watchpoint (a write to it
//! is a fault). The painted range starts above that word, so it is never written.

// The whole module is the unsafe code of the System info's memory facts: linker symbols and the
// painted stack. Every block below says why it holds.
#![allow(unsafe_code)]

use core::sync::atomic::{AtomicU8, AtomicU32, AtomicUsize, Ordering};

use esp_alloc::MemoryCapability;

use crate::pure::sysinfo::{paint_range, untouched_words};

/// The word the free stack is filled with.
const PAINT: u32 = 0x5AFE_57AC;
/// Bytes left unpainted below the painter's own frame: its locals, a window register spill and
/// the exception frame an interrupt at that point would push.
const MARGIN: usize = 1024;

/// [`STATE`]: nothing has run yet.
const IDLE: u8 = 0;
/// [`STATE`]: the first call claimed the paint and is writing it.
const PAINTING: u8 = 1;
/// [`STATE`]: the range is painted and its bounds are stored.
const PAINTED: u8 = 2;
/// [`STATE`]: the first call refused to paint (not on the main stack, or no sane range). It
/// stays so: no later call paints, whatever its stack pointer says.
const REFUSED: u8 = 3;

/// Where the one paint stands.
static STATE: AtomicU8 = AtomicU8::new(IDLE);
/// Low end of the painted range, bytes (0 until painted).
static LOW: AtomicUsize = AtomicUsize::new(0);
/// High end (exclusive) of the painted range.
static HIGH: AtomicUsize = AtomicUsize::new(0);
/// Bytes of heap arrays inside `.bss` (see [`begin_bss_heap`]).
static BSS_HEAP: AtomicU32 = AtomicU32::new(0);

// Symbols of esp-hal's linker script (`ld/sections/stack.x`, `rwdata.x`). They have no storage:
// only their addresses mean anything, so they are never read. The stack symbols have the types
// esp-hal declares for them.
unsafe extern "C" {
    static _stack_end_cpu0: u32;
    static _stack_start_cpu0: u32;
    static __stack_chk_guard: u32;
    static _data_start: u8;
    static _data_end: u8;
    static _bss_start: u8;
    static _bss_end: u8;
}

/// The address of a linker symbol. Only the address is taken (`&raw const`, which is safe on an
/// extern static), never the value, so the symbol's non-existent storage is not read.
macro_rules! sym {
    ($s:ident) => {
        (&raw const $s) as usize
    };
}

/// Bytes of internal heap the allocator manages now (the sum over the regions with the
/// internal capability; the PSRAM does not count).
fn internal_heap_bytes() -> usize {
    esp_alloc::HEAP
        .stats()
        .region_stats
        .iter()
        .flatten()
        .filter(|r| r.capabilities.contains(MemoryCapability::Internal))
        .fold(0, |n, r| n.saturating_add(r.size))
}

/// Starts measuring a heap array that lives in `.bss`: call right before adding it with
/// `esp_alloc::heap_allocator!`, and hand the result to [`end_bss_heap`] right after.
pub fn begin_bss_heap() -> usize {
    internal_heap_bytes()
}

/// Ends the measure [`begin_bss_heap`] started: what the allocator gained since is the size of
/// the `.bss` heap array, which [`static_ram`] then leaves out.
pub fn end_bss_heap(before: usize) {
    let added = internal_heap_bytes().saturating_sub(before);
    BSS_HEAP.store(u32::try_from(added).unwrap_or(u32::MAX), Ordering::Relaxed);
}

/// Bytes of static RAM without the heaps: `.data` plus `.bss` from the linker's start and end
/// symbols, less the heap array in `.bss` that the heap rows report.
pub fn static_ram() -> u32 {
    let data = sym!(_data_end).saturating_sub(sym!(_data_start));
    let bss = sym!(_bss_end).saturating_sub(sym!(_bss_start));
    let all = u32::try_from(data.saturating_add(bss)).unwrap_or(u32::MAX);
    all.saturating_sub(BSS_HEAP.load(Ordering::Relaxed))
}

/// Fills the unused part of the main stack, below the current frame, with the paint word.
///
/// Only the first call can paint: it claims the paint before anything else, and whatever the
/// first call decides (painted or refused) stays, so a refusal is never followed by a later
/// repaint, and [`main_stack`] says `None` after one. The range is
/// [`paint_range`]: above the guard word at `__stack_chk_guard`, below this frame by
/// [`MARGIN`] bytes, and only if this frame is on the main stack.
///
/// # Safety
///
/// The caller must be on the main stack (the one the chip started on) and call this before the
/// scheduler starts or any other context runs, so that nothing else executes on that stack
/// while the free part of it is overwritten: `early_init` does, as its first act. A call from a
/// task's own stack, from a second core, or after the main stack's frames below the caller's
/// have been used, could overwrite live data. The range check refuses a stack pointer outside
/// the main stack, but it cannot tell a free word of the main stack from a live one under a
/// caller that already went deeper.
#[inline(never)]
pub(crate) unsafe fn paint_stack() {
    if STATE
        .compare_exchange(IDLE, PAINTING, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }
    let marker = 0u32;
    // An address inside this function's own frame: everything below it is unused stack.
    let sp = core::ptr::addr_of!(marker) as usize;
    let Some((low, high)) = paint_range(
        sym!(_stack_end_cpu0),
        sym!(_stack_start_cpu0),
        sym!(__stack_chk_guard),
        sp,
        MARGIN,
    ) else {
        STATE.store(REFUSED, Ordering::Release);
        return;
    };
    let mut addr = low;
    while addr < high {
        // SAFETY: `low..high` lies inside the main stack (`paint_range`: above the guard word,
        // below this frame, which is inside the stack) and below this frame by at least MARGIN
        // bytes, so it holds no live frame of this or any caller (the caller promises this runs
        // first on the main stack), and nothing else writes it: one core runs, the scheduler has
        // not started, and an interrupt that fires meanwhile pushes its frame below the stack
        // pointer and has left again before this loop resumes. `addr` is word aligned (low and
        // high are) and below `high`, so each write is in range.
        unsafe { (addr as *mut u32).write_volatile(PAINT) };
        addr += 4;
    }
    LOW.store(low, Ordering::Relaxed);
    HIGH.store(high, Ordering::Relaxed);
    STATE.store(PAINTED, Ordering::Release);
}

/// The main stack: its size and the fewest bytes ever free since [`paint_stack`] (the distance
/// from the stack's low end, above the guard word, to the deepest word that was used).
/// `None` if the stack was not painted.
pub fn main_stack() -> Option<(u32, u32)> {
    if STATE.load(Ordering::Acquire) != PAINTED {
        return None;
    }
    let (low, high) = (LOW.load(Ordering::Relaxed), HIGH.load(Ordering::Relaxed));
    let words = (high - low) / 4;
    let free = untouched_words(
        words,
        // SAFETY: `low..high` is the range `paint_stack` validated and painted: inside the main
        // stack, which stays mapped and readable for the whole run, and `low` is word aligned.
        // The loads are atomic (relaxed) word reads of memory that code and interrupts may write
        // meanwhile, which is what is measured, and the memory holds initialized words (it was
        // painted); no reference to it exists. `i` is below `words`, so the address is in range.
        |i| unsafe { AtomicU32::from_ptr((low + 4 * i) as *mut u32).load(Ordering::Relaxed) },
        PAINT,
    );
    let size = sym!(_stack_start_cpu0).saturating_sub(sym!(_stack_end_cpu0));
    Some((
        u32::try_from(size).unwrap_or(u32::MAX),
        u32::try_from(free * 4).unwrap_or(u32::MAX),
    ))
}
