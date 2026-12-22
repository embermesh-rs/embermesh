//! An app's timers: when each is due. What a timer calls is the interpreter's business, which
//! knows it by the timer's id.

/// The most timers an app has at a time.
pub const MAX: usize = 16;

/// Delays beyond this are cut to it (about 49 days).
const LONGEST_MS: u64 = u32::MAX as u64;

#[derive(Clone, Copy, Debug)]
struct Timer {
    id: u32,
    due: u64,
    /// Milliseconds between two calls; 0: it fires once.
    every: u64,
}

/// A timer whose time has come.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Fired {
    /// Which one.
    pub id: u32,
    /// It is gone and does not fire again.
    pub last: bool,
}

/// The timers of one app.
#[derive(Clone, Debug, Default)]
pub struct Timers {
    list: heapless::Vec<Timer, MAX>,
    last_id: u32,
}

impl Timers {
    /// None yet.
    pub const fn new() -> Self {
        Self {
            list: heapless::Vec::new(),
            last_id: 0,
        }
    }

    /// Whether there is none.
    pub fn is_empty(&self) -> bool {
        self.list.is_empty()
    }

    /// The id the next [`Timers::start`] gives, from 1 to `i32::MAX`; `None` when there are [`MAX`]
    /// timers already.
    pub fn next_id(&self) -> Option<u32> {
        if self.list.is_full() {
            return None;
        }
        // Ids are not used again until they wrap, which skips the ones still in use.
        let mut id = self.last_id;
        loop {
            id = if id >= i32::MAX as u32 { 1 } else { id + 1 };
            if !self.list.iter().any(|t| t.id == id) {
                return Some(id);
            }
        }
    }

    /// Starts a timer that is due in `ms`, and then, if `repeat`, every `ms` (at least 1). Its id,
    /// or `None` as in [`Timers::next_id`].
    pub fn start(&mut self, now: u64, ms: u64, repeat: bool) -> Option<u32> {
        let id = self.next_id()?;
        self.last_id = id;
        let ms = ms.min(LONGEST_MS);
        let timer = Timer {
            id,
            due: now.saturating_add(ms),
            every: if repeat { ms.max(1) } else { 0 },
        };
        self.list.push(timer).ok()?;
        Some(id)
    }

    /// Ends a timer; whether it was there.
    pub fn cancel(&mut self, id: u32) -> bool {
        let at = self.list.iter().position(|t| t.id == id);
        if let Some(at) = at {
            self.list.remove(at);
        }
        at.is_some()
    }

    /// When the next one is due.
    pub fn next_due(&self) -> Option<u64> {
        self.list.iter().map(|t| t.due).min()
    }

    /// Takes the timer that has been due the longest, if any is. A repeating one starts again:
    /// calls it missed are left out, not made up for.
    pub fn fire(&mut self, now: u64) -> Option<Fired> {
        // Of two due at the same time, the first in the list, which is the one started first.
        let at = (0..self.list.len()).min_by_key(|&i| self.list[i].due)?;
        let t = &mut self.list[at];
        if t.due > now {
            return None;
        }
        let id = t.id;
        if t.every == 0 {
            self.list.remove(at);
            return Some(Fired { id, last: true });
        }
        t.due = t.due.saturating_add(t.every).max(now.saturating_add(1));
        Some(Fired { id, last: false })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn they_fire_in_order_and_once() {
        let mut t = Timers::new();
        assert_eq!((t.next_due(), t.fire(1000)), (None, None));
        let late = t.start(100, 50, false).expect("room");
        let soon = t.start(100, 10, false).expect("room");
        let also = t.start(100, 10, false).expect("room");
        assert_eq!(t.next_due(), Some(110));
        assert_eq!(t.fire(109), None);
        for id in [soon, also, late] {
            assert_eq!(t.fire(200), Some(Fired { id, last: true }));
        }
        assert!(t.is_empty());
    }

    #[test]
    fn a_repeating_one_skips_what_it_missed() {
        let mut t = Timers::new();
        let id = t.start(0, 10, true).expect("room");
        let again = Some(Fired { id, last: false });
        assert_eq!((t.fire(10), t.next_due()), (again, Some(20)));
        assert_eq!((t.fire(95), t.next_due()), (again, Some(96)));
        assert!(t.cancel(id));
        assert!(!t.cancel(id));
        assert_eq!(t.next_due(), None);
    }

    #[test]
    fn one_that_is_always_due_lets_others_fire() {
        let mut t = Timers::new();
        let busy = t.start(0, 0, true).expect("room");
        let other = t.start(0, 3, false).expect("room");
        let fired: std::vec::Vec<_> = (0..8).filter_map(|now| t.fire(now)).collect();
        assert!(fired.iter().any(|f| f.id == other));
        assert!(fired.iter().filter(|f| f.id == busy).count() > 4);
    }

    #[test]
    fn there_is_a_limit_and_ids_wrap_past_live_ones() {
        let mut t = Timers::new();
        let first = t.start(0, u64::MAX, false).expect("room");
        t.last_id = i32::MAX as u32;
        assert_eq!(t.start(u64::MAX, 5, true), Some(first + 1));
        for _ in 2..MAX {
            assert!(t.start(0, 1, false).is_some());
        }
        assert_eq!(t.start(0, 1, false), None);
        assert!(t.cancel(first));
        assert!(t.start(0, 1, false).is_some());
    }

    #[test]
    fn the_end_of_time_does_not_overflow() {
        let mut t = Timers::new();
        t.start(u64::MAX, 7, true).expect("room");
        assert!(t.fire(u64::MAX).is_some());
        assert_eq!(t.next_due(), Some(u64::MAX));
    }
}
