//! How long the things take that apps need from the main thread. Only bench builds (`lua-bench`) keep
//! and log the figures; they hold no name and no content.

use embassy_time::{Duration, Instant};

/// What was measured.
#[derive(Clone, Copy, Debug)]
pub(super) enum What {
    /// The checking and hashing of an app, from the first piece to the last, with whatever ran between.
    Hash,
    /// One turn with a piece of that.
    HashPiece,
    /// Copying an app's sources into its memory and creating its thread, with whatever ran between the
    /// pieces.
    Load,
    /// Serving a call, in one go.
    Call,
    /// A save of an app's data, from the request to the answer.
    Save,
    /// Painting an app's page or dialog, or a part, with whatever ran between the strips.
    Page,
}

/// Notes that `what` began at `since` and is over now.
pub(super) fn note(what: What, since: Instant) {
    keep(what, since.elapsed());
}

#[cfg(not(feature = "lua-bench"))]
fn keep(_: What, _: Duration) {}

#[cfg(feature = "lua-bench")]
use bench::keep;
#[cfg(feature = "lua-bench")]
pub(super) use bench::{report, reset};

#[cfg(feature = "lua-bench")]
mod bench {
    use core::sync::atomic::{AtomicU32, Ordering};

    use log::info;

    use super::{Duration, What};

    /// The longest of each kind, microseconds, in the order of [`What`].
    static WORST: [AtomicU32; 6] = [const { AtomicU32::new(0) }; 6];

    pub(super) fn keep(what: What, took: Duration) {
        let us = u32::try_from(took.as_micros()).unwrap_or(u32::MAX);
        WORST[what as usize].fetch_max(us, Ordering::Relaxed);
    }

    /// An app has just opened: the longest turn of the main thread counts from now.
    pub(in super::super) fn reset() {
        super::super::main_load::take_longest();
    }

    /// Logs the figures since the last report.
    pub(in super::super) fn report() {
        let [hash, piece, load, call, save, page] =
            WORST.each_ref().map(|w| w.swap(0, Ordering::Relaxed));
        info!(
            "bench: longest, us: main thread {} hash {hash} (piece {piece}) load {load} call {call} save {save} page {page}",
            super::super::main_load::take_longest()
        );
    }
}
