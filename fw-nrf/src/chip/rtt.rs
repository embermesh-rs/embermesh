//! RTT log drain for dev images (feature `rtt`, nRF54L15 only).
//!
//! The logger hands every formatted line to [`tee`] (`em_app::log::init_logger_tee`), the same
//! lines the USB task and the UART bridge drain from the ring, so reading RTT does not take lines
//! away from them. The up channel is non-blocking and skips a whole line when its buffer is full,
//! so a node with no probe attached never waits on it. [`panic_cause`] writes the cause of a
//! panic or fault, which the logger cannot do: it runs with the chip about to reset.
//!
//! Read it with `probe-rs attach` (see `docs/rtt.md`).

use rtt_target::ChannelMode::NoBlockSkip;
use rtt_target::{rprint, rtt_init_print};

/// Bytes of the up channel buffer: a few boot lines survive until a probe attaches.
const BUF_BYTES: usize = 2048;

/// Sets up the RTT control block and the print channel. Call once, before the logger starts.
pub fn init() {
    rtt_init_print!(NoBlockSkip, BUF_BYTES);
}

/// Logger sink: writes a formatted line (CR LF included) to the RTT channel. Lines are text, but a
/// cut at a character boundary of the 192-byte line cap can leave a partial one: sent as lossy UTF-8.
pub fn tee(line: &[u8]) {
    for chunk in line.utf8_chunks() {
        rprint!("{}", chunk.valid());
        if !chunk.invalid().is_empty() {
            rprint!("\u{FFFD}");
        }
    }
}

/// Writes the cause of a panic or fault. Safe in a fault handler: it takes only the
/// critical-section lock, which is re-entrant on a single core.
pub fn panic_cause(label: &str) {
    rprint!("\r\n*** {} ***\r\n", label);
}

/// Writes the program counter and link register of a HardFault frame.
pub fn fault_frame(pc: u32, lr: u32) {
    rprint!("fault: pc={:#010x} lr={:#010x}\r\n", pc, lr);
}
