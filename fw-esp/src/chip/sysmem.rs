//! Memory facts of the running image for the T-Deck's System info (feature `tdeck-ui`): the
//! static RAM from the linker's symbols, and the main stack's high-water mark.
//!
//! # The stack
//!
//! [`paint_stack`] runs once, first thing in `early_init`: it fills the part of the main stack
//! that lies below the current frame with a known word. [`main_stack`] later scans up from the
//! stack's low end for the first word that is no longer that word; what lies below it was never
//! used. The scan reads only, with volatile loads, and only the painted words.
//!
//! The main stack is the one the chip starts on (`_stack_end`..`_stack_start` of esp-hal's linker
//! script). esp-rtos 0.4 runs the main executor, every embassy task on it and its idle hook on
//! this stack, so one mark covers them all. The other stacks (the BLE and WiFi controller threads
//! esp-radio creates) are allocated by esp-rtos inside its private task records, which have no
//! public accessor, and they do not exist at `early_init` to be painted. The radio's interrupt
//! executor runs on whichever stack it interrupts. None of them is measured.
//!
//! esp-hal puts a guard word at `__stack_chk_guard`, watched by a data watchpoint (a write to it
//! is a fault). The painted range starts above that word, so it is never written.

// The whole module is the unsafe code of the System info's memory facts: linker symbols and the
// painted stack. Every block below says why it holds.
#![allow(unsafe_code)]

use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use crate::pure::sysinfo::untouched_words;

/// The word the free stack is filled with.
const PAINT: u32 = 0x5AFE_57AC;
/// Bytes left unpainted below the painter's own frame: its locals, a window register spill and
/// the exception frame an interrupt at that point would push.
const MARGIN: usize = 1024;

/// Low end of the painted range, bytes (0 until painted).
static LOW: AtomicUsize = AtomicUsize::new(0);
/// High end (exclusive) of the painted range.
static HIGH: AtomicUsize = AtomicUsize::new(0);
/// The range is painted and its bounds are stored.
static PAINTED: AtomicBool = AtomicBool::new(false);

// Symbols of esp-hal's linker script (`ld/sections/stack.x`, `rwdata.x`). They have no storage:
// only their addresses mean anything, so they are never read.
unsafe extern "C" {
    static _stack_end: u8;
    static _stack_start: u8;
    static __stack_chk_guard: u8;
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

/// Bytes of static RAM: `.data` plus `.bss`, from the linker's start and end symbols.
pub fn static_ram() -> u32 {
    let data = sym!(_data_end).saturating_sub(sym!(_data_start));
    let bss = sym!(_bss_end).saturating_sub(sym!(_bss_start));
    u32::try_from(data + bss).unwrap_or(u32::MAX)
}

/// Fills the unused part of the main stack, below the current frame, with the paint word.
///
/// Call once, from the main stack, before anything runs deep: `early_init` does. A second call,
/// or a call on another stack, paints nothing. It never touches the word at `__stack_chk_guard`
/// or anything below it, nor the margin under its own frame.
#[inline(never)]
pub fn paint_stack() {
    if PAINTED.load(Ordering::Acquire) {
        return;
    }
    let marker = 0u32;
    // An address inside this function's own frame: everything below it is unused stack.
    let sp = core::ptr::addr_of!(marker) as usize;
    let (end, start) = (sym!(_stack_end), sym!(_stack_start));
    // The first word above the guard word.
    let low = (sym!(__stack_chk_guard) + 4).next_multiple_of(4);
    let high = sp.saturating_sub(MARGIN) & !3;
    // Refuse unless this really is the main stack, and the range is a sane one inside it.
    if !(end <= low && low < high && sp < start) {
        return;
    }
    let mut addr = low;
    while addr < high {
        // SAFETY: `low..high` lies inside the main stack (checked above: above the guard word,
        // below the stack top) and below this frame by at least MARGIN bytes, so it holds no
        // live frame of this or any caller, and nothing else writes it: one core runs, the
        // scheduler has not started (early_init), and an interrupt that fires meanwhile pushes
        // its frame below the stack pointer and has left again before this loop resumes. `addr`
        // is word aligned (low and high are) and below `high`, so each write is in range.
        unsafe { (addr as *mut u32).write_volatile(PAINT) };
        addr += 4;
    }
    LOW.store(low, Ordering::Relaxed);
    HIGH.store(high, Ordering::Relaxed);
    PAINTED.store(true, Ordering::Release);
}

/// The main stack: its size and the fewest bytes ever free since [`paint_stack`] (the distance
/// from the stack's low end, above the guard word, to the deepest word that was used).
/// `None` if the stack was not painted.
pub fn main_stack() -> Option<(u32, u32)> {
    if !PAINTED.load(Ordering::Acquire) {
        return None;
    }
    let (low, high) = (LOW.load(Ordering::Relaxed), HIGH.load(Ordering::Relaxed));
    let words = (high - low) / 4;
    let free = untouched_words(
        words,
        // SAFETY: `low..high` is the range `paint_stack` validated and painted: inside the main
        // stack, which stays mapped and readable for the whole run. The loads are volatile word
        // reads of memory that code and interrupts may write meanwhile, which is what is
        // measured; no reference to it exists. `i` is below `words`, so the address is in range.
        |i| unsafe { ((low + 4 * i) as *const u32).read_volatile() },
        PAINT,
    );
    let size = sym!(_stack_start).saturating_sub(sym!(_stack_end));
    Some((
        u32::try_from(size).unwrap_or(u32::MAX),
        u32::try_from(free * 4).unwrap_or(u32::MAX),
    ))
}
