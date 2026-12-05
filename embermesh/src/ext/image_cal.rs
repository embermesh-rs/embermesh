//! Radio image recalibration on board-temperature drift (ZephCore `imageCalMaintenance`).
//!
//! A pure state machine: the caller asks [`ImageCal::due`], reads the board temperature only
//! when it is due, and feeds the reading to [`ImageCal::on_reading`]. The first reading is the
//! baseline. A move of [`IMAGE_CAL_DELTA_C`] or more must be seen twice, [`IMAGE_CAL_CONFIRM_MS`]
//! apart, before a recalibration is asked for; a smaller move cancels the confirmation.

use crate::role::Slot;

/// Temperature move that calls for a recalibration, degrees Celsius.
pub const IMAGE_CAL_DELTA_C: i16 = 5;
/// Routine reading interval, ms.
pub const IMAGE_CAL_POLL_MS: u32 = 3_600_000;
/// Re-read delay before acting on a first large move, ms.
pub const IMAGE_CAL_CONFIRM_MS: u32 = 15_000;
/// No reading within this long of a TX start (PA self-heating), ms.
pub const IMAGE_CAL_TX_QUIET_MS: u32 = 60_000;
/// Retry delay after a missing reading, ms.
pub const IMAGE_CAL_RETRY_MS: u32 = IMAGE_CAL_CONFIRM_MS;
/// Missing readings in a row after which the retry slows to the routine interval.
pub const IMAGE_CAL_MAX_MISSES: u8 = 3;

/// What a reading led to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImageCalStep {
    /// Nothing to do.
    Idle,
    /// Recalibrate the radio: the temperature moved from `from_c` to `to_c`.
    Recalibrate {
        /// The baseline, degrees Celsius.
        from_c: i16,
        /// The confirmed new reading, degrees Celsius.
        to_c: i16,
    },
}

/// The rule's state. All-zero is the initial state, so a blank role can hold one in `.bss`.
#[derive(Clone, Copy, Debug)]
pub struct ImageCal {
    started: bool,
    last_ms: u32,
    wait_ms: u32,
    baseline: Slot<i16>,
    confirming: bool,
    /// Missing readings in a row.
    misses: u8,
}

impl Default for ImageCal {
    fn default() -> Self {
        Self::new()
    }
}

impl ImageCal {
    /// A rule that has not read yet (due at once).
    pub const fn new() -> Self {
        Self {
            started: false,
            last_ms: 0,
            wait_ms: 0,
            baseline: Slot::Empty,
            confirming: false,
            misses: 0,
        }
    }

    /// Whether to read the temperature now: the cadence has elapsed and no TX started within
    /// [`IMAGE_CAL_TX_QUIET_MS`]. `last_tx_start_ms` is `None` before the first TX. Waiting out
    /// the quiet window does not restart the cadence.
    pub fn due(&self, now_ms: u32, last_tx_start_ms: Option<u32>) -> bool {
        self.ms_until_due(now_ms) == 0 && tx_quiet_left(now_ms, last_tx_start_ms) == 0
    }

    /// Milliseconds until the cadence elapses; 0 when it has (the TX-quiet window is not
    /// counted, see [`ms_until_ready`](Self::ms_until_ready)).
    pub fn ms_until_due(&self, now_ms: u32) -> u32 {
        if !self.started {
            return 0;
        }
        self.wait_ms
            .saturating_sub(now_ms.wrapping_sub(self.last_ms))
    }

    /// Milliseconds until [`due`](Self::due) holds: the later of the cadence and the TX-quiet
    /// window.
    pub fn ms_until_ready(&self, now_ms: u32, last_tx_start_ms: Option<u32>) -> u32 {
        self.ms_until_due(now_ms)
            .max(tx_quiet_left(now_ms, last_tx_start_ms))
    }

    /// Takes a reading made because [`due`](Self::due) held. `None` (no sensor yet) runs
    /// nothing and does not start the hourly cadence; it asks for a retry after
    /// [`IMAGE_CAL_RETRY_MS`], and after [`IMAGE_CAL_MAX_MISSES`] misses in a row (a board with
    /// no sensor) after the routine interval.
    pub fn on_reading(&mut self, now_ms: u32, temp_c: Option<f32>) -> ImageCalStep {
        let Some(temp) = temp_c.filter(|t| !t.is_nan()) else {
            self.started = true;
            self.last_ms = now_ms;
            self.misses = self.misses.saturating_add(1);
            self.wait_ms = if self.misses >= IMAGE_CAL_MAX_MISSES {
                IMAGE_CAL_POLL_MS
            } else {
                IMAGE_CAL_RETRY_MS
            };
            return ImageCalStep::Idle;
        };
        self.misses = 0;
        let temp = round_c(temp);
        self.started = true;
        self.last_ms = now_ms;
        self.wait_ms = IMAGE_CAL_POLL_MS;

        let Slot::Full(base) = self.baseline else {
            self.baseline = Slot::Full(temp);
            return ImageCalStep::Idle;
        };
        let delta = (i32::from(temp) - i32::from(base)).abs();
        if delta < i32::from(IMAGE_CAL_DELTA_C) {
            self.confirming = false;
            return ImageCalStep::Idle;
        }
        if !self.confirming {
            self.confirming = true;
            self.wait_ms = IMAGE_CAL_CONFIRM_MS;
            return ImageCalStep::Idle;
        }
        self.confirming = false;
        self.baseline = Slot::Full(temp);
        ImageCalStep::Recalibrate {
            from_c: base,
            to_c: temp,
        }
    }
}

/// Time left of the quiet window after a TX start; 0 once it has passed or no TX happened.
fn tx_quiet_left(now_ms: u32, last_tx_start_ms: Option<u32>) -> u32 {
    last_tx_start_ms.map_or(0, |t| {
        IMAGE_CAL_TX_QUIET_MS.saturating_sub(now_ms.wrapping_sub(t))
    })
}

/// Rounds half away from zero, as C `lroundf`, saturating at the `i16` range.
fn round_c(t: f32) -> i16 {
    // `as` saturates for floats.
    if t >= 0.0 {
        (t + 0.5) as i16
    } else {
        (t - 0.5) as i16
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const R: ImageCalStep = ImageCalStep::Idle;

    #[test]
    fn first_reading_is_the_baseline() {
        let mut c = ImageCal::new();
        assert!(c.due(0, None));
        assert_eq!(c.on_reading(1000, Some(25.0)), R);
        assert!(!c.due(1000, None));
        assert_eq!(c.ms_until_due(1000), IMAGE_CAL_POLL_MS);
    }

    #[test]
    fn small_moves_do_nothing() {
        let mut c = ImageCal::new();
        c.on_reading(0, Some(25.0));
        assert_eq!(c.on_reading(IMAGE_CAL_POLL_MS, Some(29.4)), R);
        assert_eq!(c.on_reading(2 * IMAGE_CAL_POLL_MS, Some(20.6)), R);
        // Still the same wait: no confirmation was started.
        assert_eq!(c.ms_until_due(2 * IMAGE_CAL_POLL_MS), IMAGE_CAL_POLL_MS);
    }

    #[test]
    fn confirm_then_recalibrate() {
        let mut c = ImageCal::new();
        c.on_reading(0, Some(25.0));
        let t1 = IMAGE_CAL_POLL_MS;
        assert_eq!(c.on_reading(t1, Some(31.0)), R);
        assert_eq!(c.ms_until_due(t1), IMAGE_CAL_CONFIRM_MS);
        assert!(!c.due(t1 + IMAGE_CAL_CONFIRM_MS - 1, None));
        let t2 = t1 + IMAGE_CAL_CONFIRM_MS;
        assert!(c.due(t2, None));
        assert_eq!(
            c.on_reading(t2, Some(32.0)),
            ImageCalStep::Recalibrate {
                from_c: 25,
                to_c: 32
            }
        );
        // New baseline, hourly cadence again.
        assert_eq!(c.ms_until_due(t2), IMAGE_CAL_POLL_MS);
        assert_eq!(c.on_reading(t2 + IMAGE_CAL_POLL_MS, Some(33.0)), R);
    }

    #[test]
    fn confirm_then_cancel() {
        let mut c = ImageCal::new();
        c.on_reading(0, Some(25.0));
        assert_eq!(c.on_reading(10, Some(-5.0)), R);
        // Back within 5 C of the baseline: cancelled, and a later big move must confirm anew.
        assert_eq!(c.on_reading(20, Some(26.0)), R);
        assert_eq!(c.ms_until_due(20), IMAGE_CAL_POLL_MS);
        assert_eq!(c.on_reading(30, Some(40.0)), R);
        assert_eq!(c.ms_until_due(30), IMAGE_CAL_CONFIRM_MS);
    }

    #[test]
    fn cold_moves_count_and_rounding_is_half_away() {
        let mut c = ImageCal::new();
        c.on_reading(0, Some(25.0));
        assert_eq!(c.on_reading(1, Some(20.0)), R);
        assert_eq!(
            c.on_reading(2, Some(19.6)),
            ImageCalStep::Recalibrate {
                from_c: 25,
                to_c: 20
            }
        );
        assert_eq!(round_c(-2.5), -3);
        assert_eq!(round_c(2.5), 3);
        assert_eq!(round_c(1e9), i16::MAX);
    }

    #[test]
    fn tx_quiet_window_defers_without_resetting_the_timer() {
        let mut c = ImageCal::new();
        c.on_reading(0, Some(25.0));
        let due = IMAGE_CAL_POLL_MS;
        // A TX 10 s before the hour: not due, and ready only 50 s later.
        let tx = Some(due - 10_000);
        assert!(!c.due(due, tx));
        assert_eq!(c.ms_until_ready(due, tx), 50_000);
        // The cadence itself is unchanged (still elapsed).
        assert_eq!(c.ms_until_due(due), 0);
        assert!(c.due(due + 50_000, tx));
        assert!(!c.due(due + 49_999, tx));
        // A first reading is held back too.
        assert!(!ImageCal::new().due(5_000, Some(1)));
    }

    #[test]
    fn missing_reading_runs_nothing_and_retries() {
        let mut c = ImageCal::new();
        assert_eq!(c.on_reading(100, None), R);
        assert_eq!(c.on_reading(100, Some(f32::NAN)), R);
        // Not the hourly cadence: a retry soon.
        assert_eq!(c.ms_until_due(100), IMAGE_CAL_RETRY_MS);
        // No baseline was taken: the next reading becomes it.
        assert_eq!(c.on_reading(20_000, Some(25.0)), R);
        assert_eq!(c.on_reading(30_000, Some(40.0)), R);
        assert_eq!(c.ms_until_due(30_000), IMAGE_CAL_CONFIRM_MS);
    }

    #[test]
    fn a_board_with_no_sensor_backs_off_to_the_hour() {
        let mut c = ImageCal::new();
        for n in 1..IMAGE_CAL_MAX_MISSES {
            c.on_reading(u32::from(n), None);
            assert_eq!(c.ms_until_due(u32::from(n)), IMAGE_CAL_RETRY_MS);
        }
        c.on_reading(10, None);
        assert_eq!(c.ms_until_due(10), IMAGE_CAL_POLL_MS);
        // A reading resets the count.
        c.on_reading(20, Some(25.0));
        c.on_reading(30, None);
        assert_eq!(c.ms_until_due(30), IMAGE_CAL_RETRY_MS);
    }

    #[test]
    fn hourly_cadence_and_wrap() {
        let mut c = ImageCal::new();
        let start = u32::MAX - 1_000;
        c.on_reading(start, Some(25.0));
        let at = start.wrapping_add(IMAGE_CAL_POLL_MS);
        assert!(!c.due(at.wrapping_sub(1), None));
        assert!(c.due(at, None));
        assert_eq!(
            c.ms_until_due(start.wrapping_add(1_000)),
            IMAGE_CAL_POLL_MS - 1_000
        );
    }
}
