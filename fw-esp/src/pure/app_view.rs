//! What the panel shows while an app has the screen, and so who gets the input.
//!
//! The app gets input only while the user sees its picture: from the first full picture that
//! reached the lit panel until the panel goes dark. Before that, and after each wake, the
//! firmware's own page is up or the panel is still dark, and what the user types is for nobody.
//! That includes what is typed while the picture is on its way: when [`View::begins`] says that the
//! app's turn begins, what is queued by then is discarded.
//!
//! A panel that wakes stays unlit until the app has sent its picture again, so that the old one is
//! not seen; an app that takes longer than [`WAKE_MS`] gets the firmware's page instead.
//!
//! A command to the panel, or a picture, that failed is tried again every [`RETRY_MS`].
//!
//! # Pages and dialogs
//!
//! An app can also describe a page or a dialog, which the firmware draws ([`Widgets`]). They are on
//! the firmware's page, and the user acts on them there. A dialog alone lies over the app's picture,
//! if that is on the panel. The picture is the app's memory, which the firmware reads only while the
//! app waits for that. So when the panel loses what is under the dialog, the firmware's page takes the
//! picture's place until the dialog is over and the app sends its picture again.
//!
//! # The firmware's question
//!
//! While the firmware asks the user about a message of the app ([`View::ask`]), its page takes the place
//! of all of that, and no input is the app's. After it the firmware's page is painted again, so that the
//! question does not stay on the panel with an app that does not draw.

use em_ui::Rect;
use em_ui::paint::Cell;

/// How long a panel that wakes waits for the app's picture, ms.
pub const WAKE_MS: u32 = 500;
/// How long after a failure the same is tried again, ms.
pub const RETRY_MS: u32 = 500;

/// How long after a question Bksp is for nobody, ms: a second press that was to cancel the question is
/// not meant for the app.
pub const AFTER_QUESTION_MS: u32 = 700;

/// Something that failed, and when it is tried again.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Retry(Option<u32>);

impl Retry {
    /// To be done at once.
    pub fn at_once(now_ms: u32) -> Self {
        Self(Some(now_ms))
    }

    /// It was tried: a failure is tried again after [`RETRY_MS`].
    pub fn tried(&mut self, ok: bool, now_ms: u32) {
        self.0 = (!ok).then(|| now_ms.wrapping_add(RETRY_MS));
    }

    /// It is still to be done.
    pub fn pending(&self) -> bool {
        self.0.is_some()
    }

    /// The time until the next try, ms: 0 when it is due, `None` with nothing to do.
    pub fn left(&self, now_ms: u32) -> Option<u32> {
        let left = self.0?.wrapping_sub(now_ms);
        Some(if (left as i32) <= 0 { 0 } else { left })
    }

    /// It is to be tried now.
    pub fn due(&self, now_ms: u32) -> bool {
        self.left(now_ms) == Some(0)
    }
}

/// What is still to be done before the user sees the UI on a panel that is awake.
#[derive(Clone, Copy, Debug, Default)]
pub struct UiPanel {
    /// The panel does not show its memory: the command failed, or an app closed before.
    pub light: Retry,
    /// Something of the UI did not get through: the whole screen is to be painted.
    paint: Retry,
}

impl UiPanel {
    /// The UI was painted, the whole screen or a part of it; `ok` if all of that got through.
    pub fn painted(&mut self, whole: bool, ok: bool, now_ms: u32) {
        // A part that got through does not repair what is missing elsewhere.
        if whole || !ok {
            self.paint.tried(ok, now_ms);
        }
    }

    /// The whole screen is to be painted now, whatever has changed.
    pub fn paint_due(&self, now_ms: u32) -> bool {
        self.paint.due(now_ms)
    }

    /// The time until one of the two is tried again, ms.
    pub fn left(&self, now_ms: u32) -> Option<u32> {
        let left = [self.light, self.paint].map(|r| r.left(now_ms));
        left.into_iter().flatten().min()
    }

    /// The panel shows the UI as it is, and nothing from before.
    pub fn seen(&self) -> bool {
        !self.light.pending() && !self.paint.pending()
    }
}

/// What came of looking for an app to open.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Turned {
    /// There was none.
    Nothing,
    /// It did not open: the user goes on with what they are doing, or reads why.
    NotOpened,
    /// An app had the screen and is gone.
    Closed,
    /// The user has left the app, which goes on without the screen.
    Left,
}

impl Turned {
    /// The UI must be painted before anything else.
    pub fn repaint(self) -> bool {
        self != Self::Nothing
    }

    /// What is queued once the UI is painted was meant for the app. Never so if the UI had the
    /// screen all the time: then it is the UI's, a digit of a PIN or the lift of a finger.
    pub fn discard(self) -> bool {
        matches!(self, Self::Closed | Self::Left)
    }
}

/// What the app has on the screen that the firmware draws.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Widgets {
    /// Nothing.
    #[default]
    None,
    /// A dialog, over whatever is there.
    Dialog,
    /// A page, with or without a dialog. It takes the picture's place.
    Page,
}

/// Whether a dialog that is painted as `new` leaves something of what it was painted as before: then
/// what is under it is to be painted again.
pub fn uncovers(old: &[Cell], new: &[Cell]) -> bool {
    let covered = |o: &Rect| new.iter().any(|n| n.rect.intersect(o) == Some(*o));
    !old.iter().all(|o| covered(&o.rect))
}

/// What the panel's memory holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Shown {
    /// Nothing of use: the panel sleeps.
    Dark,
    /// Nothing yet: the panel left its sleep at this time (ms) and waits for the app's picture.
    Waking(u32),
    /// The firmware's page.
    Page,
    /// The app's picture.
    App,
}

/// What to do now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    /// Put the panel to sleep. The app gets no input any more.
    Sleep,
    /// Take the panel out of its sleep with the light off, report it with [`View::woke`], and ask
    /// the app for its whole picture.
    Wake,
    /// Draw the firmware's page, all of it, with the app's page or dialog on it, and report it with
    /// [`View::painted`].
    Page,
    /// Light the panel and report it with [`View::lit`].
    Light,
    /// Ask the app for its whole picture again: the last one did not get through.
    Ask,
}

/// The state of the panel (see the module documentation).
#[derive(Clone, Copy, Debug)]
pub struct View {
    shown: Shown,
    /// The panel shows its memory.
    lit: bool,
    /// The app had the input when [`View::begins`] was last asked.
    began: bool,
    wake: Retry,
    light: Retry,
    picture: Retry,
    /// The firmware's page is to be drawn again.
    page: Retry,
    widgets: Widgets,
    /// The firmware asks the user something about the app.
    asks: bool,
    /// When it last stopped asking.
    asked: Option<u32>,
}

impl View {
    /// An app opens: with the firmware's page on a lit panel, or in the dark.
    pub fn new(lit: bool) -> Self {
        Self {
            shown: if lit { Shown::Page } else { Shown::Dark },
            lit,
            began: false,
            wake: Retry::default(),
            light: Retry::default(),
            picture: Retry::default(),
            page: Retry::default(),
            widgets: Widgets::None,
            asks: false,
            asked: None,
        }
    }

    /// Whether the firmware asks the user something about the app now, on its own page.
    pub fn ask(&mut self, asks: bool, now_ms: u32) {
        if core::mem::replace(&mut self.asks, asks) != asks {
            self.asked = (!asks).then_some(now_ms);
            self.spoiled(now_ms);
        }
    }

    /// What the app has on the screen now that the firmware draws.
    pub fn set_widgets(&mut self, w: Widgets) {
        self.widgets = w;
    }

    /// The screen is to be on or off, at `now_ms`. The next step this needs, if any: call it until
    /// there is none.
    pub fn follow(&mut self, on: bool, now_ms: u32) -> Option<Step> {
        if !on {
            let dark = Self {
                widgets: self.widgets,
                asks: self.asks,
                asked: self.asked,
                ..Self::new(false)
            };
            let was = core::mem::replace(self, dark);
            // `began` ends with it: the next picture on a lit panel is a new beginning.
            return (was.shown != Shown::Dark).then_some(Step::Sleep);
        }
        let ready = |r: Retry| !r.pending() || r.due(now_ms);
        match self.shown {
            Shown::Dark if ready(self.wake) => {
                self.shown = Shown::Waking(now_ms);
                Some(Step::Wake)
            }
            Shown::Dark => None,
            // No picture comes while there is a page, a dialog or a question.
            Shown::Waking(since)
                if self.asks
                    || self.widgets != Widgets::None
                    || now_ms.wrapping_sub(since) >= WAKE_MS =>
            {
                self.shown = Shown::Page;
                Some(Step::Page)
            }
            Shown::App if self.widgets == Widgets::Page => {
                self.shown = Shown::Page;
                Some(Step::Page)
            }
            Shown::Page if self.page.due(now_ms) => Some(Step::Page),
            Shown::Page | Shown::App if !self.lit && ready(self.light) => Some(Step::Light),
            Shown::Waking(_) | Shown::Page
                if !self.asks && self.widgets == Widgets::None && self.picture.due(now_ms) =>
            {
                self.picture.tried(false, now_ms);
                Some(Step::Ask)
            }
            _ => None,
        }
    }

    /// The panel left its sleep, or did not.
    pub fn woke(&mut self, ok: bool, now_ms: u32) {
        self.wake.tried(ok, now_ms);
        if !ok {
            self.shown = Shown::Dark;
        }
    }

    /// The panel shows its memory, or the command for that failed.
    pub fn lit(&mut self, ok: bool, now_ms: u32) {
        self.lit = ok;
        self.light.tried(ok, now_ms);
    }

    /// Whether the next picture must be sent in full, whatever the app says has changed.
    pub fn needs_full(&self) -> bool {
        self.shown != Shown::App
    }

    /// A picture of the app, all of it or a part, was sent to the panel's memory, or was not.
    pub fn sent(&mut self, ok: bool, full: bool, now_ms: u32) {
        if self.shown == Shown::Dark || !self.needs_full() {
            return;
        }
        if !ok {
            self.picture.tried(false, now_ms);
        } else if full {
            self.picture = Retry::default();
            self.shown = Shown::App;
        }
    }

    /// Something of the firmware's page was painted, `whole` or a part; `ok` if it got through.
    pub fn painted(&mut self, whole: bool, ok: bool, now_ms: u32) {
        // A part that got through does not repair what is missing elsewhere.
        if whole || !ok {
            self.page.tried(ok, now_ms);
        }
    }

    /// What is on the panel is spoiled, or uncovered with nobody to paint it: the firmware's page is to
    /// be drawn, in place of the picture too.
    pub fn spoiled(&mut self, now_ms: u32) {
        if matches!(self.shown, Shown::Page | Shown::App) {
            self.shown = Shown::Page;
            self.page = Retry::at_once(now_ms);
        }
    }

    /// The panel sleeps: nobody would see a picture.
    pub fn dark(&self) -> bool {
        self.shown == Shown::Dark
    }

    /// The panel shows its memory.
    pub fn is_lit(&self) -> bool {
        self.lit
    }

    /// The firmware's page is up.
    pub fn page(&self) -> bool {
        self.shown == Shown::Page
    }

    /// The user sees the app: its picture, or its page or dialog. The input is the app's, or its
    /// page's.
    pub fn app(&self) -> bool {
        let drawn = match self.shown {
            Shown::App => self.widgets != Widgets::Page,
            Shown::Page => self.widgets != Widgets::None && !self.page.pending(),
            Shown::Dark | Shown::Waking(_) => false,
        };
        drawn && self.lit && !self.asks
    }

    /// The user sees the firmware's question, all of it as it is now. The input is for that.
    pub fn question(&self) -> bool {
        self.asks && self.firmware()
    }

    /// The user sees the firmware's page with nothing of the app on it.
    fn idle(&self) -> bool {
        !self.asks && self.widgets == Widgets::None && self.firmware()
    }

    /// Whether an input at `now_ms` is for nobody: a Bksp (`bksp`) right after a question.
    fn stray(&self, bksp: bool, now_ms: u32) -> bool {
        let just = |at: u32| now_ms.wrapping_sub(at) < AFTER_QUESTION_MS;
        bksp && self.asked.is_some_and(just)
    }

    /// Whether an input at `now_ms` is the app's, or its page's. `bksp`: it is that key.
    pub fn takes(&self, bksp: bool, now_ms: u32) -> bool {
        self.app() && !self.stray(bksp, now_ms)
    }

    /// Whether Bksp closes the app at `now_ms`, because it shows nothing.
    pub fn bksp_closes(&self, now_ms: u32) -> bool {
        self.idle() && !self.stray(true, now_ms)
    }

    /// The user sees the firmware's page as it is now, whatever is on it.
    pub fn firmware(&self) -> bool {
        self.shown == Shown::Page && !self.page.pending() && self.lit
    }

    /// Whether the user sees something of the app for the first time, or again, since the last call:
    /// what was typed until now was not meant for it. Call it before any input is taken.
    pub fn begins(&mut self) -> bool {
        let app = self.app();
        let was = core::mem::replace(&mut self.began, app);
        app && !was
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// All steps that are due.
    fn steps(v: &mut View, on: bool, now: u32) -> std::vec::Vec<Step> {
        core::iter::from_fn(|| {
            let step = v.follow(on, now)?;
            if step == Step::Light {
                v.lit(true, now);
            }
            Some(step)
        })
        .collect()
    }

    /// The input queue, as the UI task handles it: what the app got of `typed` keys that came while
    /// `v` was brought to its present state, and of one key after that.
    fn app_gets(v: &mut View, typed: u32) -> u32 {
        let queued = if v.begins() { 0 } else { typed };
        if v.app() { queued + 1 } else { 0 }
    }

    #[test]
    fn no_input_before_the_first_full_picture() {
        let mut v = View::new(true);
        assert!(v.page() && !v.app() && v.needs_full());
        assert_eq!(steps(&mut v, true, 5), []);
        assert_eq!(app_gets(&mut v, 3), 0);
        v.sent(true, false, 6);
        assert!(!v.app(), "a part is not a picture");
        v.sent(true, true, 7);
        assert_eq!(steps(&mut v, true, 7), [], "lit already");
        assert!(v.app() && !v.needs_full());
        assert_eq!(app_gets(&mut v, 3), 1, "not what was typed meanwhile");
        v.sent(true, false, 8);
        assert_eq!(app_gets(&mut v, 3), 4, "from then on all of it");
    }

    #[test]
    fn a_wake_waits_for_the_picture_before_the_light() {
        let mut v = View::new(true);
        v.sent(true, true, 0);
        assert_eq!(app_gets(&mut v, 0), 1);
        assert_eq!(steps(&mut v, false, 10), [Step::Sleep]);
        assert!(v.dark() && !v.app() && !v.is_lit());
        assert_eq!(steps(&mut v, false, 20), []);
        // A picture the app drew in the dark is not on the panel.
        v.sent(true, true, 30);
        assert!(v.dark());
        assert_eq!(steps(&mut v, true, 1000), [Step::Wake]);
        v.woke(true, 1000);
        assert!(!v.app() && !v.is_lit() && v.needs_full());
        assert_eq!(steps(&mut v, true, 1000 + WAKE_MS - 1), []);
        assert_eq!(app_gets(&mut v, 3), 0);
        v.sent(true, true, 1400);
        assert!(!v.app(), "not lit yet");
        assert_eq!(steps(&mut v, true, 1400), [Step::Light]);
        assert_eq!(app_gets(&mut v, 3), 1, "a new beginning after each wake");
        assert_eq!(steps(&mut v, true, 9000), []);
        assert_eq!(app_gets(&mut v, 3), 4);
    }

    #[test]
    fn a_new_beginning_also_when_nobody_asked_in_the_dark() {
        let mut v = View::new(true);
        v.sent(true, true, 0);
        assert!(v.begins());
        assert_eq!(steps(&mut v, false, 10), [Step::Sleep]);
        assert_eq!(steps(&mut v, true, 11), [Step::Wake]);
        v.woke(true, 12);
        v.sent(true, true, 13);
        assert_eq!(steps(&mut v, true, 13), [Step::Light]);
        assert!(v.begins());
    }

    #[test]
    fn an_app_that_does_not_draw_after_a_wake_gets_the_page() {
        for now in [0, 7, u32::MAX - 100] {
            let mut v = View::new(false);
            assert_eq!(steps(&mut v, true, now), [Step::Wake]);
            v.woke(true, now);
            let late = now.wrapping_add(WAKE_MS);
            assert_eq!(steps(&mut v, true, late), [Step::Page, Step::Light]);
            assert!(v.page() && v.is_lit() && !v.app());
            assert_eq!(steps(&mut v, true, late.wrapping_add(WAKE_MS)), [], "once");
            v.sent(true, true, late);
            assert!(v.app());
        }
    }

    #[test]
    fn dark_again_before_the_picture_came() {
        let mut v = View::new(false);
        assert_eq!(steps(&mut v, true, 0), [Step::Wake]);
        assert_eq!(steps(&mut v, false, 5000), [Step::Sleep]);
        assert!(v.dark());
        assert_eq!(steps(&mut v, true, 5001), [Step::Wake]);
        assert_eq!(steps(&mut v, true, 5002), [], "the time starts anew");
    }

    #[test]
    fn a_picture_that_failed_is_asked_for_again() {
        for start in [0, u32::MAX - 700] {
            let at = |ms: u32| start.wrapping_add(ms);
            let mut v = View::new(false);
            assert_eq!(steps(&mut v, true, start), [Step::Wake]);
            v.woke(true, start);
            v.sent(false, true, at(100));
            assert_eq!(steps(&mut v, true, at(100)), []);
            assert_eq!(steps(&mut v, true, at(500)), [Step::Page, Step::Light]);
            // Not faster than this, and again and again until one gets through.
            assert_eq!(steps(&mut v, true, at(599)), []);
            assert_eq!(steps(&mut v, true, at(600)), [Step::Ask]);
            assert_eq!(steps(&mut v, true, at(1099)), []);
            assert_eq!(steps(&mut v, true, at(1100)), [Step::Ask]);
            v.sent(true, true, at(1200));
            assert!(v.app());
            assert_eq!(steps(&mut v, true, at(9000)), []);
        }
        // An app that has not drawn yet is not asked.
        let mut v = View::new(true);
        assert_eq!(steps(&mut v, true, 60_000), []);
        // Nor one whose picture is up.
        v.sent(true, true, 60_000);
        v.sent(false, true, 60_100);
        assert!(v.app());
        assert_eq!(steps(&mut v, true, 90_000), []);
    }

    #[test]
    fn a_panel_that_does_not_wake_is_woken_again() {
        let mut v = View::new(false);
        assert_eq!(v.follow(true, 0), Some(Step::Wake));
        v.woke(false, 100);
        assert!(v.dark());
        v.sent(true, true, 110);
        assert_eq!(steps(&mut v, true, 599), []);
        assert_eq!(steps(&mut v, true, 600), [Step::Wake]);
        v.woke(true, 700);
        v.sent(true, true, 750);
        assert_eq!(steps(&mut v, true, 750), [Step::Light]);
        assert!(v.app());
    }

    #[test]
    fn a_panel_that_does_not_light_is_lit_again() {
        let mut v = View::new(false);
        assert_eq!(v.follow(true, 0), Some(Step::Wake));
        v.woke(true, 0);
        v.sent(true, true, 100);
        assert_eq!(v.follow(true, 100), Some(Step::Light));
        v.lit(false, 100);
        assert_eq!(app_gets(&mut v, 3), 0, "nobody sees it");
        assert_eq!(v.follow(true, 599), None);
        assert_eq!(v.follow(true, 600), Some(Step::Light));
        v.lit(true, 600);
        assert_eq!(app_gets(&mut v, 3), 1);
        assert_eq!(v.follow(true, 5000), None);
    }

    #[test]
    fn a_retry_has_its_time() {
        let mut r = Retry::default();
        assert!(!r.pending() && !r.due(0) && r.left(0).is_none());
        let now = u32::MAX - 10;
        r.tried(false, now);
        assert_eq!(r.left(now), Some(RETRY_MS));
        assert!(!r.due(now.wrapping_add(RETRY_MS - 1)));
        assert!(r.due(now.wrapping_add(RETRY_MS)) && r.due(now.wrapping_add(9000)));
        r.tried(true, 0);
        assert!(!r.pending());
        assert!(Retry::at_once(5).due(5));
    }

    #[test]
    fn the_ui_is_seen_after_a_whole_paint_that_got_through() {
        for start in [0, u32::MAX - 700] {
            let at = |ms: u32| start.wrapping_add(ms);
            let mut p = UiPanel::default();
            assert!(p.seen() && p.left(start).is_none());
            // An app closed, and a strip of the UI did not get through: the app's is still there.
            p.painted(true, false, start);
            assert!(!p.seen() && !p.paint_due(start));
            assert_eq!(p.left(start), Some(RETRY_MS));
            p.painted(false, true, at(100));
            assert!(!p.seen(), "a part does not repair the rest");
            assert!(p.paint_due(at(RETRY_MS)));
            p.painted(true, false, at(RETRY_MS));
            assert!(!p.seen() && !p.paint_due(at(RETRY_MS)), "paced");
            p.painted(true, true, at(2 * RETRY_MS));
            assert!(p.seen() && !p.paint_due(at(9000)));
            p.painted(false, false, at(9000));
            assert!(!p.seen(), "a part can fail too");
        }
        // Nor is it seen on a panel that does not show its memory.
        let mut p = UiPanel::default();
        p.light = Retry::at_once(5);
        p.painted(true, true, 5);
        assert!(!p.seen());
        assert_eq!(p.left(5), Some(0));
        p.light.tried(true, 6);
        assert!(p.seen());
    }

    #[test]
    fn only_an_app_that_had_the_screen_takes_input_with_it() {
        assert!(!Turned::Nothing.repaint() && !Turned::Nothing.discard());
        assert!(Turned::NotOpened.repaint() && !Turned::NotOpened.discard());
        assert!(Turned::Closed.repaint() && Turned::Closed.discard());
        assert!(Turned::Left.repaint() && Turned::Left.discard());
    }

    /// Does all the steps that are due, each with success, and returns them.
    fn done(v: &mut View, on: bool, now: u32) -> std::vec::Vec<Step> {
        let mut out = std::vec::Vec::new();
        while let Some(s) = v.follow(on, now) {
            match s {
                Step::Wake => v.woke(true, now),
                Step::Page => v.painted(true, true, now),
                Step::Light => v.lit(true, now),
                Step::Sleep | Step::Ask => {}
            }
            out.push(s);
            assert!(out.len() < 10, "no end: {out:?}");
        }
        out
    }

    #[test]
    fn a_page_of_the_app_takes_the_place_of_its_picture() {
        let mut v = View::new(true);
        v.sent(true, true, 0);
        assert!(v.app() && v.begins());
        v.set_widgets(Widgets::Page);
        assert!(!v.app(), "it is not painted yet");
        assert_eq!(done(&mut v, true, 10), [Step::Page]);
        assert!(v.app() && v.page() && v.needs_full());
        // The picture comes back.
        v.set_widgets(Widgets::None);
        assert!(!v.app());
        v.sent(true, true, 20);
        assert!(v.app() && !v.page());
        assert_eq!(done(&mut v, true, 20), []);
    }

    #[test]
    fn a_dialog_lies_over_the_picture_until_that_is_lost() {
        let mut v = View::new(true);
        v.sent(true, true, 0);
        v.begins();
        v.set_widgets(Widgets::Dialog);
        assert_eq!(done(&mut v, true, 0), []);
        assert!(v.app() && !v.page() && !v.begins());
        // A smaller one took its place.
        v.spoiled(5);
        assert!(!v.app());
        assert_eq!(done(&mut v, true, 5), [Step::Page]);
        assert!(v.app() && v.page());
        // After the dark nothing waits for a picture that cannot come.
        v.sent(true, true, 6);
        assert_eq!(done(&mut v, false, 10), [Step::Sleep]);
        assert_eq!(
            done(&mut v, true, 20),
            [Step::Wake, Step::Page, Step::Light]
        );
        assert!(v.app() && v.begins());
    }

    #[test]
    fn a_page_that_did_not_get_through_is_painted_again() {
        let mut v = View::new(true);
        v.set_widgets(Widgets::Page);
        assert!(v.app() && v.begins());
        v.painted(false, false, 0);
        assert!(!v.app(), "nobody acts on half a page");
        assert_eq!(v.follow(true, RETRY_MS - 1), None);
        // A part does not repair it.
        v.painted(false, true, 100);
        assert_eq!(done(&mut v, true, RETRY_MS), [Step::Page]);
        assert!(v.app());
        // Half a picture lies over it.
        v.spoiled(RETRY_MS);
        assert_eq!(done(&mut v, true, RETRY_MS), [Step::Page]);
        // In the dark there is nothing to spoil.
        done(&mut v, false, 600);
        v.spoiled(600);
        assert!(v.dark());
    }

    #[test]
    fn a_picture_is_not_asked_for_under_a_page() {
        let mut v = View::new(true);
        v.sent(false, true, 0);
        v.set_widgets(Widgets::Page);
        assert_eq!(v.follow(true, RETRY_MS), None);
        v.set_widgets(Widgets::None);
        assert_eq!(v.follow(true, RETRY_MS), Some(Step::Ask));
    }

    #[test]
    fn a_question_takes_the_place_of_whatever_the_app_has_there() {
        for widgets in [Widgets::None, Widgets::Dialog, Widgets::Page] {
            let mut v = View::new(true);
            v.sent(true, true, 0);
            v.set_widgets(widgets);
            done(&mut v, true, 0);
            assert!(v.app() && v.begins() && !v.question());
            v.ask(true, 10);
            assert!(!v.app() && !v.question(), "it is not painted yet");
            assert_eq!(done(&mut v, true, 10), [Step::Page]);
            assert!(v.question() && !v.app() && !v.begins() && !v.idle());
            v.ask(true, 20);
            assert_eq!(done(&mut v, true, 20), [], "once");
            // What changed on it did not get through: nobody acts on what is not there.
            v.painted(false, false, 30);
            assert!(!v.question());
            assert_eq!(done(&mut v, true, 30 + RETRY_MS), [Step::Page]);
            assert!(v.question());
            // It is over, and goes from the panel although the app does nothing.
            v.ask(false, 1000);
            assert!(!v.question() && !v.app());
            assert_eq!(done(&mut v, true, 1000), [Step::Page]);
            assert_eq!(v.app(), widgets != Widgets::None);
            assert_eq!(v.idle(), widgets == Widgets::None);
            v.set_widgets(Widgets::None);
            v.sent(true, true, 1100);
            assert!(v.app() && !v.idle());
        }
    }

    #[test]
    fn what_was_typed_at_a_question_is_not_the_apps() {
        let mut v = View::new(true);
        v.sent(true, true, 0);
        assert_eq!(app_gets(&mut v, 3), 1);
        v.ask(true, 10);
        done(&mut v, true, 10);
        assert_eq!(app_gets(&mut v, 3), 0);
        v.ask(false, 20);
        done(&mut v, true, 20);
        v.sent(true, true, 30);
        assert_eq!(app_gets(&mut v, 3), 1, "a new beginning");
    }

    #[test]
    fn a_second_bksp_on_a_question_does_not_close_the_app() {
        for end in [5_000, u32::MAX - 100] {
            let mut v = View::new(true);
            assert!(v.bksp_closes(end), "an app that shows nothing");
            v.ask(true, end);
            done(&mut v, true, end);
            assert!(!v.bksp_closes(end));
            v.ask(false, end);
            done(&mut v, true, end);
            assert!(v.idle());
            assert!(!v.bksp_closes(end.wrapping_add(AFTER_QUESTION_MS - 1)));
            assert!(v.bksp_closes(end.wrapping_add(AFTER_QUESTION_MS)));
        }
        // It never closes one that shows something.
        let mut v = View::new(true);
        v.set_widgets(Widgets::Page);
        assert!(!v.bksp_closes(9_000));
    }

    #[test]
    fn a_second_bksp_on_a_question_goes_to_no_app() {
        let page = |v: &mut View, _| v.set_widgets(Widgets::Page);
        let dialog = |v: &mut View, _| v.set_widgets(Widgets::Dialog);
        let picture = |v: &mut View, now| v.sent(true, true, now);
        let shows: [fn(&mut View, u32); 3] = [page, dialog, picture];
        for end in [5_000, u32::MAX - 100] {
            for show in shows {
                let mut v = View::new(true);
                show(&mut v, end);
                done(&mut v, true, end);
                assert!(v.takes(true, end), "no question yet");
                v.ask(true, end);
                done(&mut v, true, end);
                assert!(!v.takes(true, end) && !v.takes(false, end));
                v.ask(false, end);
                show(&mut v, end);
                done(&mut v, true, end);
                let last = end.wrapping_add(AFTER_QUESTION_MS - 1);
                for now in [end, last] {
                    assert!(!v.takes(true, now) && !v.bksp_closes(now));
                    assert!(v.takes(false, now), "any other input is the app's");
                }
                let over = end.wrapping_add(AFTER_QUESTION_MS);
                assert!(v.takes(true, over) && v.takes(false, over));
            }
        }
        // An app that shows nothing gets nothing, also later.
        let mut v = View::new(true);
        v.ask(true, 0);
        v.ask(false, 0);
        done(&mut v, true, 0);
        assert!(!v.takes(true, AFTER_QUESTION_MS) && !v.takes(false, AFTER_QUESTION_MS));
    }

    #[test]
    fn a_question_in_the_dark_waits_for_the_light() {
        let mut v = View::new(true);
        v.sent(true, true, 0);
        done(&mut v, false, 10);
        v.ask(true, 20);
        assert_eq!(
            done(&mut v, false, 20),
            [],
            "an app cannot light the screen"
        );
        assert!(!v.question());
        // Its picture is not waited for.
        let all = [Step::Wake, Step::Page, Step::Light];
        assert_eq!(done(&mut v, true, 30), all);
        assert!(v.question() && !v.app());
        // Dark and lit again.
        done(&mut v, false, 40);
        assert!(!v.question());
        assert_eq!(done(&mut v, true, 50), all);
        assert!(v.question());
        // Over in the dark.
        done(&mut v, false, 60);
        v.ask(false, 70);
        assert_eq!(steps(&mut v, true, 80), [Step::Wake]);
        v.woke(true, 80);
        v.sent(true, true, 90);
        assert_eq!(done(&mut v, true, 90), [Step::Light]);
        assert!(v.app());
    }

    #[test]
    fn a_picture_that_failed_is_not_asked_for_at_a_question() {
        let mut v = View::new(true);
        v.sent(false, true, 0);
        v.ask(true, 1);
        assert_eq!(done(&mut v, true, RETRY_MS), [Step::Page]);
        v.ask(false, RETRY_MS);
        assert_eq!(done(&mut v, true, RETRY_MS), [Step::Page, Step::Ask]);
    }

    #[test]
    fn a_smaller_dialog_uncovers_what_is_under_the_last_one() {
        let cell = |x, w, hash| Cell {
            rect: Rect::new(x, 50, w, 60),
            hash,
        };
        let large = [cell(40, 240, 1)];
        assert!(!uncovers(&[], &large));
        assert!(!uncovers(&large, &[cell(40, 240, 2)]));
        assert!(!uncovers(&large, &[cell(20, 280, 2)]));
        assert!(uncovers(&large, &[cell(60, 200, 2)]));
        assert!(uncovers(&large, &[cell(60, 240, 2)]));
        assert!(uncovers(&large, &[]));
    }
}
