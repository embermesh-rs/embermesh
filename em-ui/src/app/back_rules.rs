//! What a press of the trackball means for an app, and how fast an app runs that the user has left: the
//! rules that the firmware and the simulator share. They know no hardware and no thread.
//!
//! A press is measured from its beginning. What it can do is decided then, by where the app was
//! ([`Place`]); when the app is somewhere else before the end, or another run, the press does nothing
//! more. So the click on "Return to it", held a little long, cannot leave the app again, and no press
//! that began in one app reaches the next.
//!
//! | the press began | shorter than [`LEAVE_MS`] | let go before [`CLOSE_MS`] | held for [`CLOSE_MS`] |
//! |---|---|---|---|
//! | without an app | the click came at the press | nothing | nothing |
//! | in an app that ends when it is left | the click came at the press | nothing: the app stays | closes it |
//! | in an app that may run in the background | click at the release | leaves it, if the page that says so is up | closes it |
//! | on the page about a message of any app | click at the release | nothing | closes the app |
//! | on the UI, with an app in the background | click at the release | nothing | closes the app |
//! | on a dark screen | the click came at the press, and only lights the screen | nothing | closes the app |
//!
//! When the screen goes dark under the press, or the page about a message opens or closes, a press can
//! still close the app and do nothing else: the user saw something else than what it would act on.

use crate::model::AppRun;

/// From here on a press is held, and no click any more, ms. The device then says what letting go does.
pub const LEAVE_MS: u32 = 800;
/// A press this long closes the app, ms.
pub const CLOSE_MS: u32 = 2_000;

/// Callbacks of an app in the background begin at least this far apart, ms.
pub const CALLBACK_GAP_MS: u64 = 1_000;
/// So many times as long as the last callback took such an app rests before the next.
pub const REST_FACTOR: u64 = 9;
/// One call or picture of such an app is answered in this time, ms.
pub const SERVE_MS: u32 = 100;

/// Where the app is when a press begins, or now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Place {
    /// None runs.
    None,
    /// It has the screen.
    Front {
        /// The run.
        run: AppRun,
        /// The owner has allowed it to go on in the background.
        background: bool,
    },
    /// It runs in the background.
    Behind(AppRun),
}

/// What the user has before them, as far as a press of the trackball goes: `Ui::app_sight`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sight {
    /// Where the app is.
    pub place: Place,
    /// The screen is off, so that a press only lights it.
    pub dark: bool,
    /// The page about a message of the app is up.
    pub asks: bool,
    /// The page is up that says what letting go does.
    pub told: bool,
    /// Another number whenever the screen has gone dark, or the page about a message has opened or closed.
    pub changes: u32,
}

impl Sight {
    /// No app, and a lit screen.
    pub const NONE: Self = Self {
        place: Place::None,
        dark: false,
        asks: false,
        told: false,
        changes: 0,
    };
}

/// What there is to do about a press.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Held {
    /// It is a click.
    Click,
    /// It is held: say what letting go will do.
    Notice {
        /// The user leaves the app then. Otherwise it stays in front.
        leaves: bool,
    },
    /// The user leaves the app.
    Leave,
    /// The app is to be closed.
    Close,
}

/// A press of the trackball that has not ended (see the module documentation).
#[derive(Clone, Copy, Debug)]
pub struct Press {
    began: Sight,
    since: u32,
    noticed: bool,
    /// Something else came before the user meanwhile: it can close the app and nothing more.
    spoilt: bool,
    /// Nothing comes of it any more.
    over: bool,
}

impl Press {
    /// The trackball goes down, at `now_ms` on a clock that wraps. The click, if it comes at once.
    pub fn begin(sight: Sight, now_ms: u32) -> (Self, Option<Held>) {
        let press = Self {
            began: sight,
            since: now_ms,
            noticed: false,
            spoilt: sight.dark,
            over: sight.place == Place::None,
        };
        let late = match sight.place {
            Place::None => false,
            Place::Front { background, .. } => background || sight.asks,
            Place::Behind(_) => true,
        };
        (press, (sight.dark || !late).then_some(Held::Click))
    }

    /// Letting go can leave the app, as far as the press goes.
    fn leaves(&self) -> bool {
        let goes_on = matches!(self.began.place, Place::Front { background, .. } if background);
        goes_on && !self.began.asks && !self.spoilt
    }

    /// The app has gone from where the press found it: the press means nothing any more.
    fn follow(&mut self, sight: Sight) {
        self.over |= sight.place != self.began.place;
        self.spoilt |= sight.changes != self.began.changes;
    }

    /// The trackball is still down. Each answer comes once.
    pub fn held(&mut self, sight: Sight, now_ms: u32) -> Option<Held> {
        self.follow(sight);
        let long = now_ms.wrapping_sub(self.since);
        if self.over {
            return None;
        }
        if long >= CLOSE_MS {
            self.over = true;
            return Some(Held::Close);
        }
        if long >= LEAVE_MS && !self.noticed {
            self.noticed = true;
            let front = matches!(self.began.place, Place::Front { .. });
            let leaves = self.leaves();
            return (front && !sight.asks).then_some(Held::Notice { leaves });
        }
        None
    }

    /// When to call [`Press::held`] next, on the same clock; `None` when nothing more can come.
    pub fn next_ms(&self) -> Option<u32> {
        let after = if self.noticed { CLOSE_MS } else { LEAVE_MS };
        (!self.over).then(|| self.since.wrapping_add(after))
    }

    /// The trackball is up again.
    pub fn release(mut self, sight: Sight, now_ms: u32) -> Option<Held> {
        self.follow(sight);
        if self.over {
            return None;
        }
        let long = now_ms.wrapping_sub(self.since);
        if long >= CLOSE_MS {
            // The end came before anybody looked.
            return Some(Held::Close);
        }
        if self.spoilt {
            return None;
        }
        if long >= LEAVE_MS {
            return (self.leaves() && sight.told).then_some(Held::Leave);
        }
        // Any other click came at the press.
        let late = self.began.asks || self.leaves() || matches!(self.began.place, Place::Behind(_));
        late.then_some(Held::Click)
    }
}

/// The earliest time an app in the background may begin its next callback, from when its last one began
/// and ended: [`CALLBACK_GAP_MS`] after the beginning, and after a rest [`REST_FACTOR`] times as long as
/// the callback worked. So it has at most a tenth of the processor. `rested_ms` of the callback it did not
/// work, because the device made it wait before its calls and pictures.
pub fn next_start(began_ms: u64, ended_ms: u64, rested_ms: u64) -> u64 {
    let took = ended_ms.saturating_sub(began_ms);
    let took = took.saturating_sub(rested_ms);
    let rested = ended_ms.saturating_add(took.saturating_mul(REST_FACTOR));
    rested.max(began_ms.saturating_add(CALLBACK_GAP_MS))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::AppId;

    fn run(number: u32) -> AppRun {
        let id = AppId::new(b"DICE").expect("an id");
        AppRun { id, number }
    }

    fn front(background: bool) -> Place {
        Place::Front {
            run: run(1),
            background,
        }
    }

    fn sees(place: Place) -> Sight {
        Sight {
            place,
            ..Sight::NONE
        }
    }

    fn on_dark(place: Place) -> Sight {
        let dark = true;
        Sight {
            dark,
            ..sees(place)
        }
    }

    fn asked(place: Place) -> Sight {
        let asks = true;
        Sight {
            asks,
            ..sees(place)
        }
    }

    /// All that comes of a press of `ms`, looked at every 10 ms, with the times. `sight` says what is
    /// before the user at a time. The page about the held trackball comes when it is asked for.
    fn press_as(sight: impl Fn(u32) -> Sight, ms: u32) -> std::vec::Vec<(u32, Held)> {
        // Over the end of the clock.
        let t0 = u32::MAX - 500;
        let (mut p, first) = Press::begin(sight(0), t0);
        let mut out: std::vec::Vec<_> = first.map(|h| (0, h)).into_iter().collect();
        let mut told = false;
        for at in (10..ms).step_by(10) {
            let now = Sight { told, ..sight(at) };
            let what = p.held(now, t0.wrapping_add(at));
            told |= matches!(what, Some(Held::Notice { .. }));
            out.extend(what.map(|h| (at, h)));
        }
        let now = Sight { told, ..sight(ms) };
        out.extend(p.release(now, t0.wrapping_add(ms)).map(|h| (ms, h)));
        out
    }

    fn press(sight: Sight, ms: u32) -> std::vec::Vec<(u32, Held)> {
        press_as(|_| sight, ms)
    }

    const STAYS: Held = Held::Notice { leaves: false };
    const LEAVES: Held = Held::Notice { leaves: true };

    #[test]
    fn an_app_with_the_permission_is_left_by_letting_go() {
        let at = |ms| press(sees(front(true)), ms);
        assert_eq!(at(100), [(100, Held::Click)]);
        assert_eq!(at(799), [(799, Held::Click)]);
        assert_eq!(at(900), [(800, LEAVES), (900, Held::Leave)]);
        assert_eq!(at(1999), [(800, LEAVES), (1999, Held::Leave)]);
        assert_eq!(at(2100), [(800, LEAVES), (2000, Held::Close)]);
    }

    #[test]
    fn an_app_without_it_stays_unless_the_press_is_held() {
        let at = |ms| press(sees(front(false)), ms);
        assert_eq!(at(100), [(0, Held::Click)]);
        assert_eq!(at(1999), [(0, Held::Click), (800, STAYS)]);
        let closed = [(0, Held::Click), (800, STAYS), (2000, Held::Close)];
        assert_eq!(at(5000), closed);
    }

    #[test]
    fn on_the_ui_a_long_press_closes_the_app_and_does_not_click() {
        let at = |ms| press(sees(Place::Behind(run(1))), ms);
        assert_eq!(at(100), [(100, Held::Click)]);
        assert_eq!(at(799), [(799, Held::Click)]);
        for ms in [800, 1500, 1999] {
            assert_eq!(at(ms), [], "{ms}");
        }
        assert_eq!(at(3000), [(2000, Held::Close)]);
    }

    #[test]
    fn without_an_app_every_press_is_a_click_at_once() {
        for ms in [50, 900, 5000] {
            assert_eq!(press(sees(Place::None), ms), [(0, Held::Click)]);
            assert_eq!(press(on_dark(Place::None), ms), [(0, Held::Click)]);
        }
        assert_eq!(Press::begin(sees(Place::None), 5).0.next_ms(), None);
    }

    #[test]
    fn a_press_that_lights_the_screen_leaves_nothing_but_can_close() {
        for place in [front(true), front(false)] {
            assert_eq!(press(on_dark(place), 300), [(0, Held::Click)]);
            assert_eq!(
                press(on_dark(place), 1500),
                [(0, Held::Click), (800, STAYS)],
                "{place:?}"
            );
            assert_eq!(press(on_dark(place), 2500)[2], (2000, Held::Close));
        }
        assert_eq!(
            press(on_dark(Place::Behind(run(1))), 2500),
            [(0, Held::Click), (2000, Held::Close)]
        );
    }

    #[test]
    fn a_press_counts_only_for_the_run_and_the_place_it_began_in() {
        let behind = Place::Behind(run(1));
        let next = Place::Front {
            run: run(2),
            background: true,
        };
        let changes = [
            // "Return to it", pressed for too long.
            (behind, front(true)),
            // Bksp left the app under the press.
            (front(true), behind),
            // Another run of the same app.
            (front(true), next),
            (front(true), Place::None),
            (Place::None, front(true)),
        ];
        for (began, now) in changes.map(|(began, now)| (sees(began), sees(now))) {
            for ms in [100, 900, 2500] {
                let (mut p, _) = Press::begin(began, 0);
                assert_eq!(p.held(now, ms), None, "{began:?} {now:?} {ms}");
                assert_eq!(p.next_ms(), None);
                // Also when the app comes back.
                assert_eq!(p.held(began, 2600), None);
                assert_eq!(p.release(began, 2700), None);
                let (p, _) = Press::begin(began, 0);
                assert_eq!(p.release(now, ms), None);
            }
        }
    }

    #[test]
    fn on_the_page_about_a_message_only_a_short_press_clicks_in_every_app() {
        for place in [front(true), front(false)] {
            let at = |ms| press(asked(place), ms);
            assert_eq!(at(300), [(300, Held::Click)], "{place:?}");
            assert_eq!(at(799), [(799, Held::Click)]);
            assert_eq!(at(800), []);
            assert_eq!(at(1999), []);
            assert_eq!(at(2100), [(2000, Held::Close)]);
            // On a dark screen it only lights it.
            let dark = Sight {
                dark: true,
                ..asked(place)
            };
            assert_eq!(press(dark, 300), [(0, Held::Click)]);
            assert_eq!(press(dark, 1500), [(0, Held::Click)]);
        }
    }

    #[test]
    fn a_page_that_opens_or_closes_under_the_press_leaves_it_only_the_end() {
        // Opens, closes, and does both between two looks.
        for (before, during, after) in [
            (false, true, true),
            (true, false, false),
            (true, true, true),
            (false, false, false),
        ] {
            for place in [front(true), front(false)] {
                let sight = |at: u32| Sight {
                    asks: [before, during, after][(at / 100).min(2) as usize],
                    changes: u32::from(at >= 150),
                    ..sees(place)
                };
                let rest = |ms| {
                    let mut all = press_as(sight, ms);
                    all.retain(|(at, what)| *at > 0 && *what != STAYS);
                    all
                };
                for ms in [300, 799, 900, 1999] {
                    assert_eq!(rest(ms), [], "{before} {during} {place:?} {ms}");
                }
                assert_eq!(rest(2500), [(2000, Held::Close)]);
            }
        }
        let behind = |at: u32| Sight {
            changes: u32::from(at >= 150),
            ..sees(Place::Behind(run(1)))
        };
        assert_eq!(press_as(behind, 300), []);
    }

    #[test]
    fn a_screen_that_goes_dark_under_the_press_leaves_no_app() {
        for dark_at in [10, 500, 790, 1200] {
            let sight = |at| Sight {
                dark: at >= dark_at,
                changes: u32::from(at >= dark_at),
                ..sees(front(true))
            };
            let all = press_as(sight, 1500);
            assert!(!all.iter().any(|(_, h)| *h == Held::Leave), "{all:?}");
            assert!(press_as(sight, 2500).ends_with(&[(2000, Held::Close)]));
            // Lit again before anybody looked.
            let lit = |at| Sight {
                dark: false,
                ..sight(at)
            };
            let all = press_as(lit, 1500);
            assert!(!all.iter().any(|(_, h)| *h == Held::Leave), "{all:?}");
        }
    }

    #[test]
    fn letting_go_leaves_only_under_the_page_that_says_so() {
        let sight = sees(front(true));
        let told = Sight {
            told: true,
            ..sight
        };
        let (mut p, _) = Press::begin(sight, 0);
        assert_eq!(p.held(sight, 800), Some(LEAVES));
        assert_eq!(p.release(sight, 900), None, "the page did not come");
        assert_eq!(p.release(told, 900), Some(Held::Leave));
    }

    #[test]
    fn it_says_when_to_look_again() {
        let sight = sees(front(true));
        let (mut p, _) = Press::begin(sight, 1000);
        assert_eq!(p.next_ms(), Some(1800));
        assert_eq!(p.held(sight, 1799), None);
        assert_eq!(p.held(sight, 1800), Some(LEAVES));
        assert_eq!(p.next_ms(), Some(3000));
        assert_eq!(p.held(sight, 2999), None);
        assert_eq!(p.held(sight, 3000), Some(Held::Close));
        assert_eq!(p.next_ms(), None);
        assert_eq!(p.release(sight, 3100), None, "closed once");
        // Nobody looked in between: letting go still closes, and does not leave.
        let (p, _) = Press::begin(sight, 0);
        assert_eq!(p.release(sight, 2500), Some(Held::Close));
    }

    #[test]
    fn callbacks_are_a_second_apart_and_take_a_tenth_of_the_time() {
        assert_eq!(next_start(5_000, 5_000, 0), 6_000);
        assert_eq!(next_start(5_000, 5_100, 0), 6_000);
        assert_eq!(next_start(5_000, 5_101, 0), 5_101 + 909);
        assert_eq!(next_start(5_000, 9_000, 0), 45_000);
        assert_eq!(next_start(5_000, 4_000, 0), 6_000, "a clock that went back");
        assert_eq!(next_start(0, u64::MAX, 0), u64::MAX);
        // Thirty calls of 100 ms, and 200 ms of work.
        assert_eq!(next_start(5_000, 8_200, 3_000), 8_200 + 1_800);
        assert_eq!(next_start(5_000, 5_300, 300), 6_000);
        assert_eq!(
            next_start(5_000, 9_000, 9_000),
            9_000,
            "more than all of it"
        );
    }
}
