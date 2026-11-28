//! Debug trace (feature `usb-trace`, never in a shipped image): text lines, each stamped with the
//! millisecond clock, queued from any context (thread, interrupt executor) and streamed on a
//! second USB CDC ACM interface, so the first one keeps the companion protocol.
//!
//! Lines that do not fit the pipe are dropped and counted; the next line that fits reports the
//! count.

use core::fmt::{self, Write};
use core::sync::atomic::{AtomicU32, Ordering};

use embassy_sync::blocking_mutex::Mutex;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::pipe::Pipe;
use embassy_time::Instant;
use heapless::String;

/// The bytes waiting for the host.
pub static PIPE: Pipe<CriticalSectionRawMutex, 4096> = Pipe::new();
static DROPPED: AtomicU32 = AtomicU32::new(0);
/// Makes the room check and the write one step against the other contexts.
static WRITER: Mutex<CriticalSectionRawMutex, ()> = Mutex::new(());

/// Queues one line: `<ms> <text>\r\n`. Never blocks.
pub fn line(args: fmt::Arguments<'_>) {
    let mut s: String<120> = String::new();
    let lost = DROPPED.load(Ordering::Relaxed);
    let _ = write!(s, "{} ", Instant::now().as_millis() as u32);
    if lost > 0 {
        let _ = write!(s, "[lost {lost}] ");
    }
    let _ = s.write_fmt(args);
    if s.len() > 118 {
        s.truncate(118);
    }
    let _ = s.push_str("\r\n");
    // Whole lines only: a partial write would garble the next one.
    WRITER.lock(|()| {
        if PIPE.free_capacity() >= s.len() {
            let _ = PIPE.try_write(s.as_bytes());
            if lost > 0 {
                DROPPED.fetch_sub(lost, Ordering::Relaxed);
            }
        } else {
            DROPPED.fetch_add(1, Ordering::Relaxed);
        }
    });
}
