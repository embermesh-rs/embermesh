//! The user button's gestures, as the T1's devicetree builds them from `input-longpress` and
//! `zephcore,input-multi-tap`: a hold of 1000 ms is a long press (fired while still held, as
//! the longpress filter does); shorter presses are taps, counted until 400 ms pass after the last
//! one, or at once at five. Pure: the caller feeds edges and polls with a millisecond clock.
//!
//! The T1's button is a poor contact, so the decoder is tolerant: a release that is followed by a
//! press within [`BOUNCE_MS`] is one continuous press (a dropout or bounce, so a hold keeps
//! counting towards the long press and a tap is not counted twice), a release is only final once
//! [`BOUNCE_MS`] have passed without a new press, and a press shorter than [`MIN_PRESS_MS`] is
//! noise and counts for nothing.
//!
//! [`Pad`] reads both buttons: each pin has its own [`Debounce`] (a level must hold
//! [`DEBOUNCE_MS`], as ZephCore's `gpio-keys`), only the next-page button feeds [`Taps`], and a
//! previous-page press ends a pending tap count first, so the actions come out in press order.

/// Hold time that makes a long press.
pub const LONG_MS: u32 = 1000;
/// Wait after the last tap before the count is final.
pub const TAP_WINDOW_MS: u32 = 400;
/// Taps that are final without waiting (the last entry of the tap-codes).
pub const MAX_TAPS: u8 = 5;
/// A release must stay released this long to count; a press back within it is a bounce.
pub const BOUNCE_MS: u32 = 80;
/// A press shorter than this is noise.
pub const MIN_PRESS_MS: u32 = 20;
/// After a long press has fired, the button must stay released this long before a new press
/// counts: a flaky contact opening mid-hold must not turn one hold into two long presses (which
/// would arm and confirm DFU or power off from a single hold).
pub const LONG_RELEASE_MS: u32 = 250;

/// A finished gesture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Gesture {
    /// This many short presses (1 to [`MAX_TAPS`]).
    Taps(u8),
    /// Held for [`LONG_MS`].
    Long,
}

/// The decoder.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Taps {
    count: u8,
    /// When the last counted tap ended.
    last_release: u32,
    /// When the current press began.
    pressed_at: Option<u32>,
    /// A release that is not yet final.
    released_at: Option<u32>,
    long_sent: bool,
}

impl Taps {
    /// A decoder with nothing pending.
    pub const fn new() -> Self {
        Self {
            count: 0,
            last_release: 0,
            pressed_at: None,
            released_at: None,
            long_sent: false,
        }
    }

    /// The button went down at `now` (ms, wrapping).
    pub fn press(&mut self, now: u32) {
        match self.released_at {
            // Back down inside the bounce window: the same press goes on.
            Some(r) if now.wrapping_sub(r) < self.window() => self.released_at = None,
            // A new press (a pending release is finalised first by `poll`; a stale one here
            // means poll did not run, so settle it now).
            Some(_) => {
                self.settle();
                self.start(now);
            }
            None if self.pressed_at.is_some() => {}
            None => self.start(now),
        }
    }

    /// How long a release must last to be real.
    fn window(&self) -> u32 {
        if self.long_sent {
            LONG_RELEASE_MS
        } else {
            BOUNCE_MS
        }
    }

    fn start(&mut self, now: u32) {
        self.pressed_at = Some(now);
        self.released_at = None;
        self.long_sent = false;
    }

    /// The button came up at `now`. The release only counts once it has lasted [`BOUNCE_MS`]
    /// ([`poll`](Self::poll)).
    pub fn release(&mut self, now: u32) {
        if self.pressed_at.is_some() && self.released_at.is_none() {
            self.released_at = Some(now);
        }
    }

    /// Finalises a pending release; the gesture if it was the fifth tap.
    fn settle(&mut self) -> Option<Gesture> {
        let rel = self.released_at.take()?;
        let at = self.pressed_at.take()?;
        if self.long_sent || rel.wrapping_sub(at) < MIN_PRESS_MS {
            return None;
        }
        self.count += 1;
        self.last_release = rel;
        if self.count >= MAX_TAPS {
            self.count = 0;
            return Some(Gesture::Taps(MAX_TAPS));
        }
        None
    }

    /// Checks the timers at `now`: a release that has lasted, a long press while held, or a tap
    /// count whose window ended.
    pub fn poll(&mut self, now: u32) -> Option<Gesture> {
        if let Some(rel) = self.released_at {
            if now.wrapping_sub(rel) < self.window() {
                return None;
            }
            if let Some(g) = self.settle() {
                return Some(g);
            }
        }
        if let Some(at) = self.pressed_at {
            if !self.long_sent && now.wrapping_sub(at) >= LONG_MS {
                self.long_sent = true;
                self.count = 0;
                return Some(Gesture::Long);
            }
            return None;
        }
        if self.count > 0 && now.wrapping_sub(self.last_release) >= TAP_WINDOW_MS {
            let n = self.count;
            self.count = 0;
            return Some(Gesture::Taps(n));
        }
        None
    }

    /// Ends the tap count now (the other button was pressed): a pending release is settled and
    /// the taps so far are the gesture, so the two buttons' actions stay in the order they were
    /// pressed and a tap before and a tap after a previous-page press are not one double tap.
    /// Nothing while the button is held.
    pub fn flush(&mut self) -> Option<Gesture> {
        if self.released_at.is_some()
            && let Some(g) = self.settle()
        {
            return Some(g);
        }
        if self.pressed_at.is_none() && self.count > 0 {
            let n = self.count;
            self.count = 0;
            return Some(Gesture::Taps(n));
        }
        None
    }

    /// Milliseconds until [`poll`](Self::poll) next needs to run, if a timer is pending.
    pub fn next_poll_ms(&self, now: u32) -> Option<u32> {
        if let Some(rel) = self.released_at {
            return Some(self.window().saturating_sub(now.wrapping_sub(rel)));
        }
        if let Some(at) = self.pressed_at {
            return (!self.long_sent).then(|| LONG_MS.saturating_sub(now.wrapping_sub(at)));
        }
        (self.count > 0).then(|| TAP_WINDOW_MS.saturating_sub(now.wrapping_sub(self.last_release)))
    }
}

/// How often the pad is sampled while a button is down, settling, or a gesture is pending, ms.
pub const SAMPLE_MS: u32 = 5;
/// The longest the pad sleeps with nothing happening, ms (an edge wakes it sooner).
pub const IDLE_MS: u32 = 1000;
/// A level change counts once it has held this long (ZephCore's `gpio-keys` default
/// `debounce-interval-ms`): a shorter glitch on either pin is no press and no release.
pub const DEBOUNCE_MS: u32 = 30;
/// A second press of the previous button this soon after the last one is a contact dropout.
pub const PREV_LOCKOUT_MS: u32 = 130;

/// Which button.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Btn {
    /// The user button (P1.10 on the T1): taps and long press.
    Next,
    /// The function button (P0.14 on the T1): previous page.
    Prev,
}

/// One pin's debouncer, owned by that pin alone.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Debounce {
    down: bool,
    /// When the raw level started to differ from `down`.
    since: Option<u32>,
}

impl Debounce {
    /// Released, nothing settling.
    pub const fn new() -> Self {
        Self {
            down: false,
            since: None,
        }
    }

    /// Feeds the raw level read at `now` (true = pressed). When the debounced state changes, the
    /// new state and when its level began (so a press is timed from its real start).
    pub fn feed(&mut self, now: u32, raw: bool) -> Option<(bool, u32)> {
        if raw == self.down {
            self.since = None;
            return None;
        }
        let at = *self.since.get_or_insert(now);
        if now.wrapping_sub(at) < DEBOUNCE_MS {
            return None;
        }
        self.down = raw;
        self.since = None;
        Some((raw, at))
    }

    /// A change is waiting out the debounce.
    pub fn settling(&self) -> bool {
        self.since.is_some()
    }

    /// The debounced state.
    pub fn down(&self) -> bool {
        self.down
    }
}

/// What one sampling of both buttons found. When both are set, `gesture` happened first.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Sample {
    /// The next-page button went down (a press began; it may wake the screen).
    pub next_down: bool,
    /// The previous-page button went down: its press, and its action (one per physical press).
    pub prev: bool,
    /// A finished gesture of the next-page button.
    pub gesture: Option<Gesture>,
    /// The previous-page button has been held for [`LONG_MS`] (once per hold, fired while still
    /// held). The T-Echo's touch pad uses it; the T1 ignores it.
    pub prev_long: bool,
}

/// Both buttons, each with its own debouncer; only the next-page button feeds the tap decoder.
/// Levels are read on every wake, and every [`SAMPLE_MS`] while anything is pending, so an edge
/// the task did not see in time still ends in the right state.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Pad {
    taps: Taps,
    next: Debounce,
    prev: Debounce,
    prev_last: Option<u32>,
    /// When the current hold of the previous-page button began.
    prev_hold: Option<u32>,
    /// The hold has fired its long press.
    prev_long_sent: bool,
    /// When the previous-page button was last released (settled).
    prev_released: Option<u32>,
}

impl Pad {
    /// A pad with both buttons up.
    pub const fn new() -> Self {
        Self {
            taps: Taps::new(),
            next: Debounce::new(),
            prev: Debounce::new(),
            prev_last: None,
            prev_hold: None,
            prev_long_sent: false,
            prev_released: None,
        }
    }

    /// Feeds the raw levels read at `now` (true = pressed) and polls the timers.
    pub fn sample(&mut self, now: u32, next_low: bool, prev_low: bool) -> Sample {
        let mut out = Sample::default();
        match self.next.feed(now, next_low) {
            Some((true, at)) => {
                out.next_down = true;
                self.taps.press(at);
            }
            Some((false, at)) => self.taps.release(at),
            None => {}
        }
        match self.prev.feed(now, prev_low) {
            Some((true, at)) => {
                self.prev_down(at);
                let clear = self
                    .prev_last
                    .is_none_or(|t| at.wrapping_sub(t) >= PREV_LOCKOUT_MS);
                if clear {
                    out.prev = true;
                    // The taps before this press are final now, so they act before it.
                    out.gesture = self.taps.flush();
                }
                self.prev_last = Some(at);
            }
            Some((false, at)) => self.prev_released = Some(at),
            None => {}
        }
        let held_long = self.prev_hold.is_some_and(|t| {
            let held = now.wrapping_sub(t);
            held >= LONG_MS && (held as i32) >= 0
        });
        if self.prev.down() && held_long && !self.prev_long_sent {
            self.prev_long_sent = true;
            out.prev_long = true;
        }
        if out.gesture.is_none() {
            out.gesture = self.taps.poll(now);
        }
        out
    }

    /// The previous-page button settled down at `at`. A contact that opens mid-hold and closes
    /// again within [`LONG_RELEASE_MS`] after a long press is the same hold: it must not fire a
    /// second one.
    fn prev_down(&mut self, at: u32) {
        let same_hold = self.prev_long_sent
            && self
                .prev_released
                .is_some_and(|r| at.wrapping_sub(r) < LONG_RELEASE_MS);
        if !same_hold {
            self.prev_hold = Some(at);
            self.prev_long_sent = false;
        }
        self.prev_released = None;
    }

    /// The debounced states (next, prev).
    pub fn down(&self) -> (bool, bool) {
        (self.next.down(), self.prev.down())
    }

    /// How long the task may sleep before sampling again (an edge may wake it sooner).
    pub fn wait_ms(&self, now: u32) -> u32 {
        if self.next.down() || self.prev.down() || self.next.settling() || self.prev.settling() {
            return SAMPLE_MS;
        }
        match self.taps.next_poll_ms(now) {
            Some(ms) => ms.clamp(1, IDLE_MS),
            None => IDLE_MS,
        }
    }
}

/// The press that woke the screen (or ended the splash) only does that: the action that press
/// resolves to is consumed. The mark is tied to the button that made it, so the other button's
/// next action still runs (one shared flag let a previous-page press eat the wake, and the user
/// button's page-next then ran: the buttons seemed to swap roles).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Swallow(Option<(Btn, u32)>);

impl Swallow {
    /// How long the mark lasts, ms (a 1 s hold plus margin).
    pub const MS: u32 = 1500;

    /// Nothing armed.
    pub const fn new() -> Self {
        Self(None)
    }

    /// `btn`'s press at `now` woke the screen.
    pub fn arm(&mut self, btn: Btn, now: u32) {
        self.0 = Some((btn, now));
    }

    /// An action of `btn` at `now`: true if it is the one to consume (the mark is then spent).
    pub fn take(&mut self, btn: Btn, now: u32) -> bool {
        match self.0 {
            Some((_, at)) if now.wrapping_sub(at) >= Self::MS => {
                self.0 = None;
                false
            }
            Some((b, _)) if b == btn => {
                self.0 = None;
                true
            }
            _ => false,
        }
    }
}

/// What a count of taps on the next-page button does (ZephCore's `ui_task.c` actions, in the
/// order of the board's `zephcore,input-multi-tap` tap codes).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TapAction {
    /// The next page (`KEY_1`).
    NextPage,
    /// The previous page (`KEY_LEFT`): only on a board with one button.
    PrevPage,
    /// The LED heartbeat on or off (`KEY_B`).
    Leds,
    /// Sound on or off (`KEY_D`): only on a board with a buzzer.
    Buzzer,
    /// The GPS on or off (`KEY_C`).
    Gps,
    /// A flood advert (`KEY_E`).
    FloodAdvert,
}

/// The action of `taps` taps. Two buttons (the T1): 1 next page, 2 LEDs, 3 sound (only with a
/// buzzer), 4 GPS, 5 flood advert. One button (the T096, which has no previous-page button and no
/// buzzer): ZephCore's T096 ladder puts the previous page on 2 taps and moves the LED toggle to
/// 3, so 1 next page, 2 previous page, 3 LEDs, 4 GPS, 5 flood advert. Any other count does
/// nothing.
pub fn tap_action(taps: u8, single_button: bool, buzzer: bool) -> Option<TapAction> {
    match (taps, single_button) {
        (1, _) => Some(TapAction::NextPage),
        (2, true) => Some(TapAction::PrevPage),
        (2, false) | (3, true) => Some(TapAction::Leds),
        (3, false) => buzzer.then_some(TapAction::Buzzer),
        (4, _) => Some(TapAction::Gps),
        (5, _) => Some(TapAction::FloodAdvert),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn two_button_ladder_is_the_t1_one() {
        use TapAction::*;
        let got: [_; 7] = core::array::from_fn(|n| tap_action(n as u8, false, true));
        assert_eq!(
            got,
            [
                None,
                Some(NextPage),
                Some(Leds),
                Some(Buzzer),
                Some(Gps),
                Some(FloodAdvert),
                None
            ]
        );
        // Without a buzzer the three-tap slot is dead.
        assert_eq!(tap_action(3, false, false), None);
        assert_eq!(tap_action(2, false, false), Some(Leds));
    }

    #[test]
    fn one_button_ladder_is_zephcores_t096_one() {
        use TapAction::*;
        for buzzer in [false, true] {
            let got: [_; 7] = core::array::from_fn(|n| tap_action(n as u8, true, buzzer));
            assert_eq!(
                got,
                [
                    None,
                    Some(NextPage),
                    Some(PrevPage),
                    Some(Leds),
                    Some(Gps),
                    Some(FloodAdvert),
                    None
                ]
            );
        }
        assert_eq!(tap_action(u8::MAX, true, false), None);
        assert_eq!(tap_action(MAX_TAPS + 1, false, true), None);
    }

    /// One tap of 80 ms at `at`, polled until it settles; the gesture that came out, if any.
    fn tap(t: &mut Taps, at: u32) -> Option<Gesture> {
        t.press(at);
        t.release(at + 80);
        t.poll(at + 80 + BOUNCE_MS)
    }

    #[test]
    fn one_tap_is_final_after_the_window() {
        let mut t = Taps::new();
        assert_eq!(tap(&mut t, 0), None);
        let end = 80 + BOUNCE_MS;
        assert_eq!(t.poll(80 + 399), None);
        assert_eq!(t.poll(80 + 400), Some(Gesture::Taps(1)));
        assert_eq!(t.poll(10_000), None);
        assert!(end < 80 + 400);
    }

    #[test]
    fn taps_inside_the_window_accumulate() {
        let mut t = Taps::new();
        tap(&mut t, 0);
        tap(&mut t, 300);
        tap(&mut t, 600);
        assert_eq!(t.poll(680 + 399), None);
        assert_eq!(t.poll(680 + 400), Some(Gesture::Taps(3)));
    }

    #[test]
    fn the_fifth_tap_is_immediate_and_resets() {
        let mut t = Taps::new();
        for i in 0..4 {
            assert_eq!(tap(&mut t, i * 200), None);
        }
        assert_eq!(tap(&mut t, 800), Some(Gesture::Taps(5)));
        assert_eq!(t.poll(5000), None);
    }

    #[test]
    fn a_bounce_inside_a_tap_is_not_a_second_tap() {
        let mut t = Taps::new();
        t.press(0);
        t.release(40);
        // Bounces back down 10 ms later, then up for good.
        t.press(50);
        t.release(90);
        assert_eq!(t.poll(90 + BOUNCE_MS), None);
        assert_eq!(t.poll(90 + 400), Some(Gesture::Taps(1)));
    }

    #[test]
    fn a_dropout_in_a_hold_does_not_break_the_long_press() {
        let mut t = Taps::new();
        t.press(0);
        // The contact opens for 30 ms at 500 ms and closes again.
        t.release(500);
        assert_eq!(t.poll(520), None);
        t.press(530);
        assert_eq!(t.poll(999), None);
        assert_eq!(t.poll(1000), Some(Gesture::Long));
        assert_eq!(t.poll(1500), None);
        t.release(1600);
        assert_eq!(t.poll(1600 + BOUNCE_MS), None);
        assert_eq!(t.poll(9000), None);
    }

    #[test]
    fn a_dropout_after_a_long_press_does_not_make_a_second_long_press() {
        let mut t = Taps::new();
        t.press(0);
        assert_eq!(t.poll(1000), Some(Gesture::Long));
        // The contact opens for 200 ms, then the same finger is still holding.
        t.release(1500);
        assert_eq!(t.poll(1500 + 100), None);
        t.press(1700);
        assert_eq!(t.poll(1700 + LONG_MS + 500), None, "still the same hold");
        assert_eq!(t.next_poll_ms(4000), None);
        t.release(4000);
        t.poll(4000 + LONG_RELEASE_MS);
        // A real lift (300 ms) and a new hold is a second long press.
        t.press(4000 + 300);
        assert_eq!(t.poll(4300 + LONG_MS), Some(Gesture::Long));
    }

    #[test]
    fn noise_shorter_than_the_minimum_press_counts_for_nothing() {
        let mut t = Taps::new();
        t.press(0);
        t.release(5);
        assert_eq!(t.poll(5 + BOUNCE_MS), None);
        assert_eq!(t.poll(5_000), None);
        assert_eq!(t.next_poll_ms(5_000), None);
    }

    #[test]
    fn a_long_press_fires_while_held_once_and_its_release_is_silent() {
        let mut t = Taps::new();
        t.press(0);
        assert_eq!(t.poll(999), None);
        assert_eq!(t.next_poll_ms(900), Some(100));
        assert_eq!(t.poll(1000), Some(Gesture::Long));
        assert_eq!(t.poll(2000), None);
        assert_eq!(t.next_poll_ms(2000), None);
        t.release(2500);
        assert_eq!(t.poll(2500 + BOUNCE_MS), None);
        assert_eq!(t.poll(9000), None);
    }

    #[test]
    fn a_release_without_a_press_is_ignored_and_the_clock_may_wrap() {
        let mut t = Taps::new();
        t.release(5);
        assert_eq!(t.poll(100), None);
        let near = u32::MAX - 40;
        t.press(near);
        t.release(near.wrapping_add(80));
        assert_eq!(t.poll(near.wrapping_add(80 + BOUNCE_MS)), None);
        assert_eq!(t.poll(near.wrapping_add(80 + 400)), Some(Gesture::Taps(1)));
    }

    #[test]
    fn a_second_press_is_ignored_while_down() {
        let mut t = Taps::new();
        t.press(0);
        t.press(300);
        assert_eq!(
            t.poll(1000),
            Some(Gesture::Long),
            "timed from the first edge"
        );
    }

    #[test]
    fn next_poll_tracks_the_timers() {
        let mut t = Taps::new();
        assert_eq!(t.next_poll_ms(0), None);
        t.press(0);
        t.release(80);
        assert_eq!(t.next_poll_ms(80), Some(BOUNCE_MS));
        t.poll(80 + BOUNCE_MS);
        assert_eq!(t.next_poll_ms(300), Some(180));
        assert_eq!(t.next_poll_ms(900), Some(0));
    }

    /// Runs the UI task's loop against a button timeline: `levels` are (time, next_low) changes.
    /// The task wakes at `wait_ms` or at a level change (the edge), samples, and may be blocked
    /// for `block` ms after each wake (a flush or a melody). Returns every gesture with its time.
    fn run(levels: &[(u32, bool)], block: u32, until: u32) -> std::vec::Vec<(u32, Gesture)> {
        let level_at = |t: u32| {
            levels
                .iter()
                .take_while(|(at, _)| *at <= t)
                .last()
                .is_some_and(|l| l.1)
        };
        let mut pad = Pad::new();
        let mut out = std::vec::Vec::new();
        let mut t = 0;
        while t <= until {
            let sample = pad.sample(t, level_at(t), false);
            if let Some(g) = sample.gesture {
                out.push((t, g));
            }
            let timer = t + pad.wait_ms(t);
            let edge = levels.iter().map(|l| l.0).find(|&at| at > t);
            t = edge.map_or(timer, |e| e.min(timer)) + block;
        }
        out
    }

    #[test]
    fn a_quick_single_press_is_one_page_next_at_400_ms() {
        // Realistic taps: 40 to 150 ms down. The sampler may be late after each wake (`block`);
        // the debounce needs the level seen held for 30 ms, so a late sampler only keeps presses
        // that outlast the debounce plus the lateness (on the radio executor it is not late).
        for down in [40, 60, 90, 150] {
            for block in [0, 5, 15, 30] {
                if down < DEBOUNCE_MS + 2 * (SAMPLE_MS + block) {
                    continue;
                }
                let g = run(&[(1000, true), (1000 + down, false)], block, 3000);
                assert_eq!(g.len(), 1, "down {down} block {block}: {g:?}");
                let (at, kind) = g[0];
                assert_eq!(kind, Gesture::Taps(1));
                let want = 1000 + down + TAP_WINDOW_MS;
                assert!(
                    at >= want && at <= want + 2 * (SAMPLE_MS + block),
                    "at {at} want {want} ({down},{block})"
                );
            }
        }
    }

    #[test]
    fn nothing_is_lost_when_the_timers_are_idle_for_a_second() {
        // The only wakes are the idle 1 s tick and the button's own edges.
        let g = run(&[(5321, true), (5401, false)], 0, 9000);
        assert_eq!(g.len(), 1);
        assert!(g[0].0 <= 5401 + TAP_WINDOW_MS + SAMPLE_MS);
    }

    #[test]
    fn a_release_that_arrives_during_a_busy_flush_is_still_seen() {
        // Pressed, then the task is late by 30 ms after every wake and the release lands in it.
        let g = run(&[(1000, true), (1110, false)], 30, 3000);
        assert_eq!(g.len(), 1, "{g:?}");
        assert_eq!(g[0].1, Gesture::Taps(1));
    }

    #[test]
    fn a_bouncy_quick_press_is_still_one_tap() {
        let g = run(
            &[
                (1000, true),
                (1006, false),
                (1012, true),
                (1060, false),
                (1068, true),
                (1090, false),
            ],
            0,
            3000,
        );
        assert_eq!(
            g.iter().map(|x| x.1).collect::<std::vec::Vec<_>>(),
            [Gesture::Taps(1)]
        );
    }

    #[test]
    fn two_separate_taps_are_two_not_one_and_a_hold_is_one_long() {
        let g = run(
            &[(1000, true), (1070, false), (1250, true), (1320, false)],
            0,
            3000,
        );
        assert_eq!(
            g.iter().map(|x| x.1).collect::<std::vec::Vec<_>>(),
            [Gesture::Taps(2)]
        );
        let h = run(&[(1000, true), (2600, false)], 0, 5000);
        assert_eq!(
            h.iter().map(|x| x.1).collect::<std::vec::Vec<_>>(),
            [Gesture::Long]
        );
        assert!(h[0].0 >= 2000 && h[0].0 <= 2000 + SAMPLE_MS);
    }

    #[test]
    fn the_previous_button_fires_once_per_press_with_bounce() {
        // Down with a bounce, held, a dropout inside the lockout, released; then a real second
        // press 400 ms after the first.
        let p = [
            (1000, true),
            (1004, false),
            (1008, true),
            (1090, false),
            (1100, true),
            (1180, false),
            (1400, true),
            (1470, false),
        ];
        let g = run2(&[], &p, None, 3000);
        assert_eq!(kinds(&g), ["prev", "prev"], "{g:?}");
        assert!(g[0].0 >= 1008 + DEBOUNCE_MS && g[0].0 <= 1008 + DEBOUNCE_MS + SAMPLE_MS);
        let mut pad = Pad::new();
        assert!(!pad.sample(0, false, true).prev, "not yet settled");
        assert!(pad.sample(DEBOUNCE_MS, false, true).prev);
        assert!(!pad.sample(100, false, true).prev, "held");
    }

    #[test]
    fn wait_is_short_while_a_button_is_down_or_settling_and_long_when_idle() {
        let mut pad = Pad::new();
        assert_eq!(pad.wait_ms(0), IDLE_MS);
        pad.sample(0, true, false);
        assert_eq!(pad.wait_ms(1), SAMPLE_MS, "settling");
        pad.sample(DEBOUNCE_MS, true, false);
        assert_eq!(pad.wait_ms(DEBOUNCE_MS), SAMPLE_MS, "down");
        pad.sample(100, false, false);
        pad.sample(100 + DEBOUNCE_MS, false, false);
        assert!(pad.wait_ms(101 + DEBOUNCE_MS) <= BOUNCE_MS);
    }

    fn kinds(g: &[(u32, std::string::String)]) -> std::vec::Vec<&str> {
        g.iter().map(|x| x.1.as_str()).collect()
    }

    /// Both buttons: the sampler's loop (wake at `wait_ms` or at any level change) against two
    /// timelines of (time, pressed) changes. Events: (time, "prev" or the gesture).
    fn run2(
        next: &[(u32, bool)],
        prev: &[(u32, bool)],
        stall: Option<(u32, u32)>,
        until: u32,
    ) -> std::vec::Vec<(u32, std::string::String)> {
        let at = |l: &[(u32, bool)], t: u32| {
            l.iter()
                .take_while(|(a, _)| *a <= t)
                .last()
                .is_some_and(|x| x.1)
        };
        let mut pad = Pad::new();
        let mut out = std::vec::Vec::new();
        let mut t = 0;
        while t <= until {
            let s = pad.sample(t, at(next, t), at(prev, t));
            if let Some(g) = s.gesture {
                out.push((t, std::format!("{g:?}")));
            }
            if s.prev {
                out.push((t, "prev".into()));
            }
            let timer = t + pad.wait_ms(t);
            let edge = next
                .iter()
                .chain(prev)
                .map(|l| l.0)
                .filter(|&a| a > t)
                .min();
            let mut wake = edge.map_or(timer, |e| e.min(timer));
            // A stall: the sampler is frozen from `from` for `len` ms (it should not be, on the
            // radio executor; this checks the decoder survives it anyway).
            if let Some((from, len)) = stall
                && wake >= from
                && wake < from + len
            {
                wake = from + len;
            }
            t = wake;
        }
        out
    }

    #[test]
    fn the_first_tap_after_boot_is_a_page_next() {
        // Idle ticks every second from boot; the first tap lands 3.2 s in.
        let g = run2(&[(3200, true), (3260, false)], &[], None, 6000);
        assert_eq!(g.len(), 1, "{g:?}");
        assert_eq!(g[0].1, "Taps(1)");
        assert!(g[0].0 >= 3660 && g[0].0 <= 3660 + 2 * SAMPLE_MS);
    }

    #[test]
    fn bottom_then_top_quickly_gives_a_prev_and_a_page_next() {
        for gap in [30, 100, 150, 200, 300] {
            let g = run2(
                &[(1000 + gap, true), (1000 + gap + 70, false)],
                &[(1000, true), (1060, false)],
                None,
                4000,
            );
            let kinds: std::vec::Vec<_> = g.iter().map(|x| x.1.as_str()).collect();
            assert_eq!(kinds, ["prev", "Taps(1)"], "gap {gap}: {g:?}");
        }
        // And the other way round: the page-next is not held back behind the later prev.
        let g = run2(
            &[(1000, true), (1070, false)],
            &[(1150, true), (1210, false)],
            None,
            4000,
        );
        let kinds: std::vec::Vec<_> = g.iter().map(|x| x.1.as_str()).collect();
        assert_eq!(kinds, ["Taps(1)", "prev"], "{g:?}");
    }

    #[test]
    fn a_press_whose_release_lands_in_a_50_ms_stall_is_one_tap() {
        let g = run2(&[(1000, true), (1110, false)], &[], Some((1090, 50)), 4000);
        assert_eq!(g.len(), 1, "{g:?}");
        assert_eq!(g[0].1, "Taps(1)");
    }

    #[test]
    fn two_quick_prev_presses_inside_the_lockout_are_one() {
        let g = run2(
            &[],
            &[(1000, true), (1040, false), (1120, true), (1160, false)],
            None,
            3000,
        );
        assert_eq!(g.len(), 1, "{g:?}");
    }

    #[test]
    fn top_bottom_top_is_page_next_prev_page_next_not_a_double_tap() {
        // Before the fix this was [prev, Taps(2)]: the prev press did not end the tap count, so
        // the two page-next taps became the LED toggle and the order of the actions was swapped.
        let g = run2(
            &[(1000, true), (1070, false), (1300, true), (1370, false)],
            &[(1150, true), (1210, false)],
            None,
            4000,
        );
        assert_eq!(kinds(&g), ["Taps(1)", "prev", "Taps(1)"], "{g:?}");
    }

    #[test]
    fn a_prev_press_while_the_next_button_is_held_does_not_cut_the_hold() {
        let g = run2(
            &[(1000, true), (2500, false)],
            &[(1300, true), (1360, false)],
            None,
            4000,
        );
        assert_eq!(kinds(&g), ["prev", "Long"], "{g:?}");
    }

    #[test]
    fn short_glitches_on_either_pin_are_no_press() {
        // 1 to 25 ms low: an RF or supply glitch, shorter than the 30 ms debounce.
        for len in [1, 10, 25] {
            let g = run2(
                &[(1000, true), (1000 + len, false)],
                &[(2000, true), (2000 + len, false)],
                None,
                4000,
            );
            assert!(g.is_empty(), "len {len}: {g:?}");
            let mut pad = Pad::new();
            let mut down = false;
            for t in (0..200).step_by(5) {
                let s = pad.sample(t, (50..50 + len).contains(&t), false);
                down |= s.next_down;
            }
            assert!(!down, "len {len}: a glitch must not wake the screen");
        }
    }

    #[test]
    fn rapid_prev_presses_180_ms_apart_all_count() {
        let p = [
            (1000, true),
            (1070, false),
            (1180, true),
            (1250, false),
            (1360, true),
            (1430, false),
        ];
        assert_eq!(run2(&[], &p, None, 3000).len(), 3);
    }

    #[test]
    fn rapid_alternating_presses_keep_their_order_and_count() {
        // Top and bottom alternately, one every 200 ms, 70 ms each.
        let mut next = std::vec::Vec::new();
        let mut prev = std::vec::Vec::new();
        for i in 0..6u32 {
            let at = 1000 + i * 200;
            let l = if i % 2 == 0 { &mut next } else { &mut prev };
            l.push((at, true));
            l.push((at + 70, false));
        }
        let g = run2(&next, &prev, None, 5000);
        assert_eq!(
            kinds(&g),
            ["Taps(1)", "prev", "Taps(1)", "prev", "Taps(1)", "prev"],
            "{g:?}"
        );
    }

    #[test]
    fn the_wake_swallow_belongs_to_the_button_that_woke_the_screen() {
        // The user button wakes the screen; a quick previous-page press acts, and the user
        // button's own page-next (400 ms later) is the one consumed.
        let mut s = Swallow::new();
        s.arm(Btn::Next, 1000);
        assert!(!s.take(Btn::Prev, 1150), "the other button acts");
        assert!(s.take(Btn::Next, 1470), "the waking press is consumed");
        assert!(!s.take(Btn::Next, 2000), "only once");
        // And the other way round.
        s.arm(Btn::Prev, 3000);
        assert!(!s.take(Btn::Next, 3400));
        assert!(s.take(Btn::Prev, 3000));
        // A mark that is never used expires.
        s.arm(Btn::Next, 5000);
        assert!(!s.take(Btn::Next, 5000 + Swallow::MS));
    }

    /// Samples the pad every `SAMPLE_MS` over `[from, to]` with the pad held (`down`); the times at
    /// which a previous-page long press fired.
    fn prev_long_times(pad: &mut Pad, from: u32, to: u32, down: bool) -> std::vec::Vec<u32> {
        (from..=to)
            .step_by(SAMPLE_MS as usize)
            .filter(|&t| pad.sample(t, false, down).prev_long)
            .collect()
    }

    #[test]
    fn a_held_prev_button_fires_one_long_press() {
        let mut pad = Pad::new();
        let fired = prev_long_times(&mut pad, 0, 3 * LONG_MS, true);
        assert_eq!(fired.len(), 1, "{fired:?}");
        assert!(fired[0] >= LONG_MS && fired[0] <= LONG_MS + DEBOUNCE_MS + SAMPLE_MS);
        // The release and the next hold fire again.
        assert!(prev_long_times(&mut pad, 4000, 4400, false).is_empty());
        assert_eq!(
            prev_long_times(&mut pad, 4500, 4500 + 2 * LONG_MS, true).len(),
            1
        );
    }

    #[test]
    fn a_short_prev_press_is_not_a_long_press() {
        let mut pad = Pad::new();
        assert!(prev_long_times(&mut pad, 0, LONG_MS - 300, true).is_empty());
        assert!(prev_long_times(&mut pad, LONG_MS - 296, 3000, false).is_empty());
        // And it still counts as an ordinary press.
        let mut pad = Pad::new();
        assert!(pad.sample(0, false, true).prev || pad.sample(DEBOUNCE_MS, false, true).prev);
    }

    #[test]
    fn a_dropout_after_the_long_press_is_the_same_hold() {
        let mut pad = Pad::new();
        let mut fired = prev_long_times(&mut pad, 0, LONG_MS + 100, true);
        // The contact opens for 100 ms (under the long-release time) and closes again.
        let t0 = LONG_MS + 104;
        fired.extend(prev_long_times(&mut pad, t0, t0 + 100, false));
        fired.extend(prev_long_times(&mut pad, t0 + 104, t0 + 3 * LONG_MS, true));
        assert_eq!(fired.len(), 1, "{fired:?}");
    }

    #[test]
    fn a_dropout_before_the_long_press_restarts_the_count() {
        let mut pad = Pad::new();
        let mut fired = prev_long_times(&mut pad, 0, 600, true);
        fired.extend(prev_long_times(&mut pad, 604, 800, false));
        fired.extend(prev_long_times(&mut pad, 804, 804 + LONG_MS - 100, true));
        assert!(fired.is_empty(), "{fired:?}");
    }

    #[test]
    fn the_next_button_never_fires_a_prev_long_press() {
        let mut pad = Pad::new();
        for t in (0..3000).step_by(SAMPLE_MS as usize) {
            assert!(!pad.sample(t, true, false).prev_long);
        }
    }
}
