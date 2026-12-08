//! The GT911 touch data: the register layout, the mapping from the panel's raw coordinates to
//! the landscape screen, and the Down / Move / Up state of one finger.

/// The screen's width in the landscape orientation (the panel's long axis).
pub const SCREEN_W: u16 = 320;
/// The screen's height in the landscape orientation.
pub const SCREEN_H: u16 = 240;
/// A position must differ from the last reported one by at least this many pixels on an axis to
/// be a [`Phase::Move`].
pub const MOVE_THRESHOLD_PX: u16 = 2;
/// A finger that has not been reported for this long (milliseconds) has gone: the controller
/// reports every frame while it is touched, so silence means a lost release.
pub const LOST_UP_MS: u64 = 500;

/// Where a touch is in its life.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    /// First contact.
    Down,
    /// The finger moved by at least [`MOVE_THRESHOLD_PX`].
    Move,
    /// The finger left, at its last position.
    Up,
}

/// One touch event in screen coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Event {
    /// X, 0..[`SCREEN_W`], left to right.
    pub x: u16,
    /// Y, 0..[`SCREEN_H`], top to bottom.
    pub y: u16,
    /// The phase.
    pub phase: Phase,
}

/// The status register's content: `(buffer ready, number of touch points)`.
pub fn parse_status(status: u8) -> (bool, u8) {
    (status & 0x80 != 0, status & 0x0F)
}

/// The first point's raw `(x, y)` from the bytes read at 0x814F (track id, x lo, x hi, y lo,
/// y hi, ...), or `None` for a short read.
pub fn parse_point(b: &[u8]) -> Option<(u16, u16)> {
    let [_, xl, xh, yl, yh, ..] = *b else {
        return None;
    };
    Some((u16::from_le_bytes([xl, xh]), u16::from_le_bytes([yl, yh])))
}

/// Maps the panel's raw point (native portrait 240x320) to the landscape screen. The T-Deck's
/// devicetree has the panel x and y swapped and x inverted: the screen's x is the raw y, the
/// screen's y is the raw x counted from the other end. Out-of-range values are clamped.
///
/// Source: ZephCore's `t_deck_procpu.dts` (GT911 node: `swapped-x-y`, `inverted-x`, native
/// 240x320). NOT yet verified on hardware: the orientation may need correcting.
pub fn to_screen(raw_x: u16, raw_y: u16) -> (u16, u16) {
    let x = raw_y.min(SCREEN_W - 1);
    let y = (SCREEN_H - 1) - raw_x.min(SCREEN_H - 1);
    (x, y)
}

/// Turns the samples of one finger into events.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Tracker {
    /// The last reported position while the finger is down.
    last: Option<(u16, u16)>,
    /// When the finger was last seen (milliseconds).
    seen_ms: u64,
}

impl Tracker {
    /// A tracker with no finger down.
    pub const fn new() -> Self {
        Self {
            last: None,
            seen_ms: 0,
        }
    }

    /// Whether a finger is down.
    pub fn is_down(&self) -> bool {
        self.last.is_some()
    }

    /// A new frame from the controller at `now_ms`: the screen position of the finger, or
    /// `None` when nothing touches the panel.
    pub fn update(&mut self, sample: Option<(u16, u16)>, now_ms: u64) -> Option<Event> {
        match (self.last, sample) {
            (None, None) => None,
            (None, Some((x, y))) => {
                self.last = Some((x, y));
                self.seen_ms = now_ms;
                Some(Event {
                    x,
                    y,
                    phase: Phase::Down,
                })
            }
            (Some((x, y)), None) => {
                self.last = None;
                Some(Event {
                    x,
                    y,
                    phase: Phase::Up,
                })
            }
            (Some((lx, ly)), Some((x, y))) => {
                self.seen_ms = now_ms;
                if lx.abs_diff(x) >= MOVE_THRESHOLD_PX || ly.abs_diff(y) >= MOVE_THRESHOLD_PX {
                    self.last = Some((x, y));
                    Some(Event {
                        x,
                        y,
                        phase: Phase::Move,
                    })
                } else {
                    None
                }
            }
        }
    }

    /// Called when a poll found no new frame: ends a touch that has been silent for
    /// [`LOST_UP_MS`].
    pub fn idle(&mut self, now_ms: u64) -> Option<Event> {
        if self.last.is_some() && now_ms.saturating_sub(self.seen_ms) >= LOST_UP_MS {
            self.update(None, now_ms)
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_bits() {
        assert_eq!(parse_status(0x81), (true, 1));
        assert_eq!(parse_status(0x80), (true, 0));
        assert_eq!(parse_status(0x01), (false, 1));
        assert_eq!(parse_status(0x00), (false, 0));
        // The high count bits are not part of the count.
        assert_eq!(parse_status(0xF5), (true, 5));
    }

    #[test]
    fn point_bytes() {
        assert_eq!(
            parse_point(&[0, 0x10, 0x00, 0x34, 0x01, 9, 0, 0]),
            Some((16, 308))
        );
        assert_eq!(parse_point(&[0, 1, 0, 2]), None);
        assert_eq!(parse_point(&[]), None);
    }

    #[test]
    fn mapping_corners() {
        // Raw (0,0) is the panel's top-left in portrait: bottom-left of the landscape screen.
        assert_eq!(to_screen(0, 0), (0, 239));
        assert_eq!(to_screen(239, 0), (0, 0));
        assert_eq!(to_screen(0, 319), (319, 239));
        assert_eq!(to_screen(239, 319), (319, 0));
        // Out of range is clamped, never wrapped.
        assert_eq!(to_screen(u16::MAX, u16::MAX), (319, 0));
    }

    fn ev(x: u16, y: u16, phase: Phase) -> Option<Event> {
        Some(Event { x, y, phase })
    }

    #[test]
    fn down_move_up() {
        let mut t = Tracker::new();
        assert_eq!(t.update(None, 0), None);
        assert_eq!(t.update(Some((10, 20)), 10), ev(10, 20, Phase::Down));
        assert!(t.is_down());
        // One pixel is jitter.
        assert_eq!(t.update(Some((11, 21)), 20), None);
        assert_eq!(t.update(Some((12, 20)), 30), ev(12, 20, Phase::Move));
        // Slow drift is measured from the last reported position.
        assert_eq!(t.update(Some((13, 20)), 40), None);
        assert_eq!(t.update(Some((13, 22)), 50), ev(13, 22, Phase::Move));
        assert_eq!(t.update(None, 60), ev(13, 22, Phase::Up));
        assert!(!t.is_down());
        assert_eq!(t.update(None, 70), None);
    }

    #[test]
    fn lost_release_ends_the_touch() {
        let mut t = Tracker::new();
        assert_eq!(t.idle(1000), None);
        t.update(Some((5, 6)), 100);
        assert_eq!(t.idle(100 + LOST_UP_MS - 1), None);
        assert_eq!(t.idle(100 + LOST_UP_MS), ev(5, 6, Phase::Up));
        assert_eq!(t.idle(100 + LOST_UP_MS + 1), None);
    }

    #[test]
    fn held_still_keeps_the_touch_alive() {
        let mut t = Tracker::new();
        t.update(Some((5, 6)), 0);
        t.update(Some((5, 6)), 400);
        assert_eq!(t.idle(800), None);
    }
}
