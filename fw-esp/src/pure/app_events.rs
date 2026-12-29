//! The input on its way from the user to a running app, and the app's output on its way to the log.

use core::fmt::Write as _;

use em_lua::host::{Event, Phase};
use em_ui::screens::appui::ITEM_DIALOG;
use em_ui::{InputEvent, Key, TouchPhase};

/// Events that wait for the app.
pub const EVENTS: usize = 32;

/// The queue to an app. A full one drops the newest event, but never forgets that the app must send
/// its picture again, that there are new messages, the answer to the app's request to send, or that a
/// finger was lifted: an app that saw it go down always sees that. What the user does on a page of the
/// app must not be lost either: whoever sends it asks for [`Events::room`] first.
#[derive(Clone, Debug, Default)]
pub struct Events {
    /// The last place is for the lift only.
    queue: heapless::Deque<Event, { EVENTS + 1 }>,
    /// The app was sent a finger that went down, and not yet its lift.
    finger: bool,
    /// These three are kept outside the queue, so that they always have room.
    redraw: bool,
    news: bool,
    /// There is at most one request to send at a time, and so one answer.
    answer: Option<u8>,
    /// The app is held back: it gets nothing.
    held: bool,
}

impl Events {
    /// Nothing waits.
    pub const fn new() -> Self {
        Self {
            queue: heapless::Deque::new(),
            finger: false,
            redraw: false,
            news: false,
            answer: None,
            held: false,
        }
    }

    /// Holds the app back, or lets it go on. What comes meanwhile waits here.
    pub fn hold(&mut self, on: bool) {
        self.held = on;
    }

    /// Whether the app is held back. No timer that is due may get to it either.
    pub fn held(&self) -> bool {
        self.held
    }

    /// Whether the next event of any kind is taken.
    pub fn room(&self) -> bool {
        self.queue.len() < EVENTS
    }

    /// Adds an event. A finger's moves with nothing between them become one.
    pub fn push(&mut self, ev: Event) {
        const fn moved(ev: &Event) -> bool {
            matches!(
                ev,
                Event::Touch {
                    phase: Phase::Move,
                    ..
                }
            )
        }
        match ev {
            Event::Redraw => {
                self.redraw = true;
                return;
            }
            Event::News => {
                self.news = true;
                return;
            }
            Event::Answer { code } => {
                self.answer = Some(code);
                return;
            }
            _ => {}
        }
        let mut room = self.room();
        if let Event::Touch { phase, .. } = ev {
            match phase {
                Phase::Down => self.finger |= room,
                Phase::Move if !self.finger => return,
                Phase::Move => {}
                // The last place is free: a finger goes down only when one before it is free too,
                // and nothing else takes it.
                Phase::Up => room = core::mem::take(&mut self.finger),
            }
        }
        match self.queue.back_mut() {
            Some(last) if moved(last) && moved(&ev) => *last = ev,
            _ if room => drop(self.queue.push_back(ev)),
            // Full: the user presses again.
            _ => {}
        }
    }

    /// The next event: a redraw first, then an answer and the news, then the oldest. None while the
    /// app is held back.
    pub fn pop(&mut self) -> Option<Event> {
        if self.held {
            return None;
        }
        if core::mem::take(&mut self.redraw) {
            return Some(Event::Redraw);
        }
        if let Some(code) = self.answer.take() {
            return Some(Event::Answer { code });
        }
        if core::mem::take(&mut self.news) {
            return Some(Event::News);
        }
        self.queue.pop_front()
    }

    /// The user has left the app: what they did last is not for it any more. The choice of a button in a
    /// dialog stays, for which the app waits, and so does what does not come from the user. The lift of a
    /// finger that is down is to be pushed after this ([`Input::cancel`]).
    pub fn leave(&mut self) {
        let mut kept = heapless::Deque::new();
        while let Some(ev) = self.queue.pop_front() {
            if matches!(ev, Event::Ui { item, .. } if item == ITEM_DIALOG) {
                // It has the length of the one it came from.
                let _ = kept.push_back(ev);
            }
        }
        self.queue = kept;
    }

    /// Forgets everything. Nobody is held back any more.
    pub fn clear(&mut self) {
        *self = Self::new();
    }
}

/// Turns the user's input into an app's events. A gesture that did not begin in the app (its
/// finger was down when the app got the screen, or woke the screen) is not the app's.
#[derive(Clone, Debug, Default)]
pub struct Input {
    /// Where the finger is that the app saw touch the screen.
    finger: Option<(u16, u16)>,
}

impl Input {
    /// The event for `ev`. `mine`: whether the app may have it.
    pub fn event(&mut self, ev: InputEvent, mine: bool) -> Option<Event> {
        let ev = match ev {
            InputEvent::Key(k) => Event::Key(match k {
                Key::Char(b) | Key::Other(b) => b,
                Key::Enter => b'\r',
                Key::Backspace => 0x08,
            }),
            InputEvent::Ball { dx, dy } => Event::Ball { dx, dy },
            InputEvent::Click => Event::Click,
            InputEvent::Touch { x, y, phase } => {
                let phase = match phase {
                    TouchPhase::Down => {
                        self.finger = mine.then_some((x, y));
                        Phase::Down
                    }
                    TouchPhase::Move => Phase::Move,
                    TouchPhase::Up => Phase::Up,
                };
                let at = self.finger.as_mut()?;
                *at = (x, y);
                if phase == Phase::Up {
                    self.finger = None;
                }
                return Some(Event::Touch { x, y, phase });
            }
        };
        mine.then_some(ev)
    }

    /// The app gets no input from now on: the lift of the finger it still sees on the screen.
    pub fn cancel(&mut self) -> Option<Event> {
        self.finger.take().map(|(x, y)| Event::Touch {
            x,
            y,
            phase: Phase::Up,
        })
    }
}

/// The most time between an input and its handling in which it still counts as made then, ms.
pub const LATE_MS: u32 = 100;

/// Since when the queue of inputs has not been empty, after one was put in at `now_ms`: `waiting` are in
/// it now, with that one. `before` is the last answer.
pub fn waits_since(before: u32, now_ms: u32, waiting: usize) -> u32 {
    if waiting <= 1 { now_ms } else { before }
}

/// Whether an input that is handled at `now_ms` may have waited, where the time of an input decides
/// something. `since_ms` is the last answer of [`waits_since`]: it is no younger than that.
pub fn is_late(now_ms: u32, since_ms: u32) -> bool {
    now_ms.wrapping_sub(since_ms) > LATE_MS
}

/// The longest line of an app's output in the log.
pub const LINE: usize = 120;

/// Cuts an app's output into lines for the log. Whatever the app prints, a line holds printable
/// ASCII only, so it cannot start a line of its own, move the terminal's cursor or change its
/// colours. (A backslash is doubled, so an escape cannot be faked either.)
#[derive(Clone, Debug, Default)]
pub struct Lines(heapless::String<LINE>);

impl Lines {
    /// Adds a byte; hands a line that is complete to `f`.
    pub fn push(&mut self, b: u8, mut f: impl FnMut(&str)) {
        if b == b'\n' {
            f(&self.0);
            self.0.clear();
            return;
        }
        if self.0.len() + 4 > LINE {
            self.flush(&mut f);
        }
        // There is room for the longest form, four characters.
        let _ = match b {
            b'\\' => self.0.write_str("\\\\"),
            b' '..=b'~' => self.0.write_char(char::from(b)),
            _ => write!(self.0, "\\x{b:02x}"),
        };
    }

    /// Hands the started line to `f`, if there is one.
    pub fn flush(&mut self, mut f: impl FnMut(&str)) {
        if !self.0.is_empty() {
            f(&self.0);
            self.0.clear();
        }
    }
}

/// `name` with everything but letters, digits, spaces and plain punctuation replaced: for the log
/// and the screen's title. The name comes with the app.
pub fn plain_name<const N: usize>(name: &str) -> heapless::String<N> {
    let mut out = heapless::String::new();
    for c in name.chars() {
        let c = if c.is_alphanumeric() || matches!(c, ' ' | '-' | '_' | '.') {
            c
        } else {
            '?'
        };
        if out.push(c).is_err() {
            break;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use std::string::{String, ToString};
    use std::vec::Vec;

    use super::*;

    fn touch(x: u16, phase: TouchPhase) -> InputEvent {
        InputEvent::Touch { x, y: 1, phase }
    }

    fn drain(q: &mut Events) -> Vec<Event> {
        core::iter::from_fn(|| q.pop()).collect()
    }

    #[test]
    fn a_full_queue_keeps_the_oldest_and_the_redraw() {
        let mut q = Events::new();
        for i in 0..40 {
            q.push(Event::Key(i));
        }
        q.push(Event::Redraw);
        q.push(Event::Redraw);
        let got = drain(&mut q);
        assert_eq!(got.len(), 1 + EVENTS);
        assert_eq!(got[0], Event::Redraw, "first, once");
        assert_eq!(got[EVENTS], Event::Key(EVENTS as u8 - 1));
        assert_eq!(q.pop(), None);
        q.push(Event::Click);
        q.push(Event::Redraw);
        q.clear();
        assert_eq!(q.pop(), None);
    }

    #[test]
    fn news_and_an_answer_are_never_lost() {
        let mut q = Events::new();
        for i in 0..40 {
            assert_eq!(q.room(), i < EVENTS);
            q.push(Event::Key(1));
        }
        q.push(Event::News);
        q.push(Event::Answer { code: 2 });
        q.push(Event::News);
        q.push(Event::Redraw);
        let got = drain(&mut q);
        let first = [Event::Redraw, Event::Answer { code: 2 }, Event::News];
        assert_eq!(got[..3], first);
        assert_eq!(got.len(), 3 + EVENTS, "the news once");
        q.push(Event::News);
        q.push(Event::Answer { code: 0 });
        q.clear();
        assert_eq!(q.pop(), None);
    }

    #[test]
    fn what_the_user_did_before_leaving_is_not_for_the_app() {
        let ev = |phase| Event::Touch { x: 1, y: 1, phase };
        let ui = |item| Event::Ui {
            page: 1,
            item,
            arg: 1,
        };
        let mut q = Events::new();
        q.push(ev(Phase::Down));
        for e in [ui(3), ui(ITEM_DIALOG), Event::Click, Event::Key(1)] {
            q.push(e);
        }
        q.push(Event::News);
        q.push(Event::Answer { code: 1 });
        q.leave();
        // The lift that the firmware puts there: the app has seen the finger before it was left.
        q.push(ev(Phase::Up));
        let want = [
            Event::Answer { code: 1 },
            Event::News,
            ui(ITEM_DIALOG),
            ev(Phase::Up),
        ];
        assert_eq!(drain(&mut q), want);
    }

    #[test]
    fn an_app_that_is_held_back_gets_all_of_it_later() {
        let ev = |phase| Event::Touch { x: 1, y: 1, phase };
        let mut q = Events::new();
        q.push(ev(Phase::Down));
        q.hold(true);
        // The lift that the firmware puts there, and what goes on without the user.
        q.push(ev(Phase::Up));
        q.push(Event::News);
        for _ in 0..EVENTS + 5 {
            q.push(Event::Click);
        }
        assert!(q.held() && q.pop().is_none());
        q.push(Event::Answer { code: 2 });
        q.push(Event::Redraw);
        assert_eq!(q.pop(), None);
        q.hold(false);
        let got = drain(&mut q);
        let first = [
            Event::Redraw,
            Event::Answer { code: 2 },
            Event::News,
            ev(Phase::Down),
            ev(Phase::Up),
        ];
        assert_eq!(got[..5], first);
        assert_eq!(got.len(), 3 + EVENTS);
        // The next app is not held back.
        q.hold(true);
        q.clear();
        q.push(Event::Click);
        assert_eq!(q.pop(), Some(Event::Click));
    }

    #[test]
    fn moves_in_a_row_become_one() {
        let ev = |x, phase| Event::Touch { x, y: 1, phase };
        let mut q = Events::new();
        for e in [
            ev(1, Phase::Down),
            ev(2, Phase::Move),
            ev(3, Phase::Move),
            Event::Click,
            ev(4, Phase::Move),
            ev(5, Phase::Move),
            ev(5, Phase::Up),
        ] {
            q.push(e);
        }
        let want = [
            ev(1, Phase::Down),
            ev(3, Phase::Move),
            Event::Click,
            ev(5, Phase::Move),
            ev(5, Phase::Up),
        ];
        assert_eq!(drain(&mut q), want);
        // Also with a full queue: the last place follows the finger.
        q.push(ev(0, Phase::Down));
        q.push(Event::Click);
        for i in 0..EVENTS as u16 + 5 {
            q.push(Event::Click);
            q.push(ev(i, Phase::Move));
        }
        q.push(ev(99, Phase::Move));
        assert_eq!(drain(&mut q).last(), Some(&ev(99, Phase::Move)));
    }

    #[test]
    fn a_lift_is_never_dropped_and_never_alone() {
        let ev = |x, phase| Event::Touch { x, y: 1, phase };
        let up = |q: &mut Events| drain(q).last() == Some(&ev(9, Phase::Up));
        // Before the finger, or after it: the queue fills up with other events.
        for before in 0..EVENTS + 5 {
            let mut q = Events::new();
            for _ in 0..before {
                q.push(Event::Ball { dx: 1, dy: 0 });
            }
            q.push(ev(1, Phase::Down));
            for _ in 0..EVENTS + 5 {
                q.push(Event::Key(b'x'));
                q.push(ev(2, Phase::Move));
            }
            q.push(ev(9, Phase::Up));
            q.push(Event::Click);
            let down = before < EVENTS;
            assert_eq!(up(&mut q), down, "{before}");
        }
        // Gestures without end into a full queue: each finger that goes down is lifted.
        let mut q = Events::new();
        let mut on = false;
        for i in 0..500 {
            q.push(ev(1, Phase::Down));
            q.push(Event::Key(1));
            q.push(ev(9, Phase::Up));
            for _ in 0..i % 4 {
                match q.pop() {
                    Some(Event::Touch { phase, .. }) => {
                        assert_eq!(on, phase == Phase::Up);
                        on = !on;
                    }
                    Some(_) => {}
                    None => break,
                }
            }
        }
    }

    #[test]
    fn keys_go_as_the_keyboards_bytes() {
        let mut input = Input::default();
        for b in 1..=255 {
            let key = Key::from_keyboard_byte(b).expect("a key");
            let ev = InputEvent::Key(key);
            assert_eq!(input.event(ev, true), Some(Event::Key(b)));
            assert_eq!(input.event(ev, false), None);
        }
        let ball = InputEvent::Ball { dx: -1, dy: 2 };
        assert_eq!(input.event(ball, true), Some(Event::Ball { dx: -1, dy: 2 }));
        assert_eq!(input.event(InputEvent::Click, true), Some(Event::Click));
        assert_eq!(input.event(InputEvent::Click, false), None);
    }

    #[test]
    fn a_gesture_belongs_to_whoever_saw_it_begin() {
        let mut input = Input::default();
        // Down before the app had the screen.
        assert_eq!(input.event(touch(1, TouchPhase::Move), true), None);
        assert_eq!(input.event(touch(1, TouchPhase::Up), true), None);
        // The touch that woke the screen.
        assert_eq!(input.event(touch(1, TouchPhase::Down), false), None);
        assert_eq!(input.event(touch(2, TouchPhase::Move), true), None);
        assert_eq!(input.event(touch(2, TouchPhase::Up), true), None);
        // Its own, to the end.
        for phase in [TouchPhase::Down, TouchPhase::Move, TouchPhase::Up] {
            assert!(input.event(touch(3, phase), true).is_some());
        }
        assert_eq!(input.event(touch(3, TouchPhase::Up), true), None);
    }

    #[test]
    fn a_gesture_ends_for_the_app_when_the_screen_goes_dark() {
        let mut input = Input::default();
        assert_eq!(input.cancel(), None);
        let _ = input.event(touch(1, TouchPhase::Down), true);
        let _ = input.event(touch(4, TouchPhase::Move), true);
        let up = Event::Touch {
            x: 4,
            y: 1,
            phase: Phase::Up,
        };
        assert_eq!(input.cancel(), Some(up));
        assert_eq!(input.cancel(), None);
        assert_eq!(input.event(touch(5, TouchPhase::Up), true), None);
    }

    /// The queue of inputs: when each was made, and what [`waits_since`] says.
    #[derive(Default)]
    struct Queue {
        made: std::collections::VecDeque<u32>,
        since: u32,
    }

    impl Queue {
        fn put(&mut self, now: u32) {
            self.made.push_back(now);
            self.since = waits_since(self.since, now, self.made.len());
        }

        /// Handles all of them: whether each was late.
        fn handle(&mut self, now: u32) -> Vec<bool> {
            let made = core::mem::take(&mut self.made);
            made.iter().map(|_| is_late(now, self.since)).collect()
        }
    }

    #[test]
    fn a_finger_is_not_late_when_each_event_is_handled_as_it_comes() {
        for start in [0, 5_000, u32::MAX - 60] {
            let mut q = Queue::default();
            // Down, some moves and up, long after the last input.
            for ms in [0, 20, 40, 60, 400] {
                q.put(start.wrapping_add(ms));
                assert_eq!(q.handle(start.wrapping_add(ms + 5)), [false]);
            }
            // A short stall holds up two of them.
            let at = |ms| start.wrapping_add(10_000 + ms);
            q.put(at(0));
            q.put(at(50));
            assert_eq!(q.handle(at(LATE_MS)), [false, false]);
        }
    }

    #[test]
    fn input_that_waited_is_late() {
        for start in [0, u32::MAX - 60] {
            let at = |ms| start.wrapping_add(ms);
            let mut q = Queue::default();
            q.put(at(0));
            assert_eq!(q.handle(at(LATE_MS + 1)), [true]);
            // A young one behind an old one does not make that young.
            q.put(at(1_000));
            q.put(at(2_500));
            assert_eq!(q.handle(at(2_501)), [true, true]);
            q.put(at(2_600));
            assert_eq!(q.handle(at(2_610)), [false]);
        }
    }

    fn lines(text: &[u8]) -> Vec<String> {
        let mut out = Vec::new();
        let mut l = Lines::default();
        for &b in text {
            l.push(b, |s| out.push(s.to_string()));
        }
        l.flush(|s| out.push(s.to_string()));
        out
    }

    #[test]
    fn output_cannot_pose_as_the_firmwares() {
        assert_eq!(lines(b"a\n\nb"), ["a", "", "b"]);
        assert_eq!(
            lines(b"x\r\x1b[2JINFO \\x41 \xc3\xa4\0"),
            ["x\\x0d\\x1b[2JINFO \\\\x41 \\xc3\\xa4\\x00"]
        );
        assert!(lines(b"").is_empty());
        let all: Vec<u8> = (0..=255).cycle().take(5000).collect();
        for l in lines(&all) {
            assert!(l.len() <= LINE);
            assert!(l.bytes().all(|b| (b' '..=b'~').contains(&b)), "{l}");
        }
        // Nothing is lost where a long line is cut.
        assert_eq!(lines(&[b'x'; 1000]).concat(), "x".repeat(1000));
        assert_eq!(lines(&[7; 1000]).concat(), "\\x07".repeat(1000));
    }

    #[test]
    fn names_are_made_plain() {
        let plain = |s: &str| plain_name::<16>(s).to_string();
        assert_eq!(plain("Bouncer 2_a-b.c"), "Bouncer 2_a-b.c");
        assert_eq!(plain("Zürich\n\x1b[0m"), "Zürich???0m");
        assert_eq!(plain("a\u{202e}b\u{200b}"), "a?b?");
        assert_eq!(plain(&"é".repeat(20)), "é".repeat(8), "cut between letters");
        assert_eq!(plain(""), "");
    }
}
