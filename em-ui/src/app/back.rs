//! What the UI has to do with an app that the user has left and that goes on in the background: the mark
//! in the status bar, its row in the Apps list, and the words when it is left, closed or ends by itself.
//!
//! The firmware holds the app and tells the UI ([`Ui::app_leave`], [`Ui::app_returned`],
//! [`Ui::app_ended`]). The UI asks the node to bring it back or to close it
//! ([`AppCmd::Show`], [`AppCmd::Close`]), always for one run ([`AppRun`]), and shows only what the
//! firmware has told since: pressing a key changes nothing here by itself.
//!
//! Such an app has no way to the screen. What is shown about it comes from its name, as the owner
//! allowed it, and from words of the device.

use alloc::string::String;
use heapless::String as HString;

use super::Ui;
use super::app_page::{AppEnd, EndCause, SHORT_MAX, Shown, short_to};
use super::back_rules::{Place, Sight};
use super::fw::FAIL_TOAST_MS;
use crate::model::{AppCmd, AppRun};
use crate::screens::appui::AppUi;
use crate::screens::card_apps::Page;
use crate::screens::overlay::{TOAST_GAP, TOAST_MS, TOAST_TITLE_W, TOAST_W};
use crate::text::{self, Face};

/// The mark in the status bar while an app runs in the background.
pub(crate) const MARK: &str = "APP";
/// In how many apps' rows the list says why they ended.
const ENDS_MAX: usize = 8;

/// The app that runs in the background.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Kept {
    /// Which run of which app, and what it may do.
    pub app: Shown,
    /// Its name, as the owner allowed it.
    pub name: HString<24>,
}

impl Kept {
    /// Which run of which app.
    pub fn run(&self) -> AppRun {
        self.app.run
    }
}

/// How an app in the background ended, for a toast and its row: [`AppEnd`] without the app's own words.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BackEnd {
    /// The user closed it.
    User,
    /// It ended by itself, without an error.
    Finished,
    /// With an error. Its own message is not shown.
    Error,
    /// The device ended it.
    Cause(EndCause),
    /// Something the user has just done says it all: another app takes its place, or it is not allowed any
    /// more.
    Quiet,
}

impl From<AppEnd<'_>> for BackEnd {
    fn from(end: AppEnd<'_>) -> Self {
        match end {
            AppEnd::User => Self::User,
            AppEnd::Finished => Self::Finished,
            AppEnd::Error(_) => Self::Error,
            AppEnd::Cause(c) => Self::Cause(c),
            AppEnd::Quiet => Self::Quiet,
        }
    }
}

impl BackEnd {
    /// Why, for the user; `None` when nothing is said.
    pub(crate) fn text(self) -> Option<&'static str> {
        Some(match self {
            BackEnd::User => "You closed it.",
            BackEnd::Finished => "It ended by itself.",
            BackEnd::Error => "It had an error.",
            // The page about an app that had the screen has room for more.
            BackEnd::Cause(EndCause::WifiOn) => "WiFi was turned on.",
            BackEnd::Cause(EndCause::NeededScreen) => "The screen was needed.",
            BackEnd::Cause(c) => c.text(),
            BackEnd::Quiet => return None,
        })
    }

    /// What the row of the app says until it is opened again: only when the user has not ended it.
    pub(crate) fn trace(self) -> Option<HString<48>> {
        if self == BackEnd::User {
            return None;
        }
        let why = self.text()?;
        let mut s = HString::new();
        let _ = s.push_str("Closed: ");
        // A sentence of its own in the toast, and the end of one here. WiFi keeps its capital.
        let own = why.starts_with("It ") || why.starts_with("The ");
        for (i, c) in why.chars().enumerate() {
            let c = if i == 0 && own {
                c.to_ascii_lowercase()
            } else {
                c
            };
            let _ = s.push(c);
        }
        Some(s)
    }
}

/// Something about the app in the background that the user has not seen yet, with its name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum BackNotice {
    /// It was left, and goes on.
    Left(HString<24>),
    /// It is over.
    Ended(HString<24>, BackEnd),
}

/// The start of an app's name.
fn name_of(name: &str) -> HString<24> {
    let mut out = HString::new();
    for c in name.chars() {
        if out.push(c).is_err() {
            break;
        }
    }
    out
}

/// The title of a toast with `text`: the app's name between `before` and `after`, cut until both have room
/// beside each other. The reason counts more than the end of a long name.
fn title(before: &str, name: &str, after: &str, text: &str) -> String {
    let wide = |face: Face, s: &str| text::width(&face.font(), s);
    let room = TOAST_TITLE_W.min(TOAST_W.saturating_sub(TOAST_GAP + wide(Face::Small, text)));
    let mut chars = SHORT_MAX;
    loop {
        let t = alloc::format!("{before}{}{after}", short_to(name, chars));
        if chars <= 1 || wide(Face::BodyBold, &t) <= room {
            return t;
        }
        chars -= 1;
    }
}

const LEFT_TEXT: &str = "Still running. Return from Apps.";

fn left_title(name: &str) -> String {
    title("Left ", name, "", LEFT_TEXT)
}

fn ended_title(name: &str, end: BackEnd) -> String {
    title("", name, " closed", end.text().unwrap_or_default())
}

/// The rest of the device, for [`Ui::app_leave`]: what it does with the app that the user leaves.
pub trait LeftApp {
    /// It has to stay in front all the same: it is to end, or waits for a word of the user's.
    fn stays(&self) -> bool;
    /// Tells the app's calls that it is in the background: `AppApi::set_background`. They may say no.
    #[must_use = "the app may have to stay in front"]
    fn to_background(&mut self) -> bool;
    /// The sound driver stops, and gets nothing more of the app.
    fn silence(&mut self);
    /// What the user did last, and was not acted on yet, is for nobody. The finger is not the app's.
    fn drop_input(&mut self);
    /// The app's page and dialog.
    fn pages(&mut self) -> &mut AppUi;
}

impl Ui {
    /// What the user has before them, for a press of the trackball.
    pub fn app_sight(&self) -> Sight {
        let place = match (&self.app, &self.apps.card.kept) {
            (Some(a), _) => Place::Front {
                run: a.app.run,
                background: a.app.background,
            },
            (None, Some(k)) => Place::Behind(k.run()),
            (None, None) => Place::None,
        };
        Sight {
            place,
            dark: !self.screen_on,
            asks: self.prompt.is_some(),
            told: self.app_hold_shown(),
            changes: self.changes,
        }
    }

    /// Something else is before the user than when a press began.
    pub(super) fn press_changes(&mut self) {
        self.changes = self.changes.wrapping_add(1);
    }

    /// The user leaves the app that has the screen, if that can be now. Returns whether it went: then the
    /// UI is where it was, with the app as the first row of the Apps list, and ignores input at first, as
    /// after [`Ui::app_ended`]: what the user did last was meant for the app. Call [`Ui::sync`] or
    /// [`Ui::tick`] next. The page about the held trackball is gone in any case.
    ///
    /// Every device leaves an app by this function, because the order counts: the app's calls are the first to
    /// know, before anything of the screen is the UI's. Nothing here waits.
    ///
    /// The press or the key that leaves an app must have begun while this app was in front.
    pub fn app_leave(&mut self, app: &mut impl LeftApp, now_ms: u32) -> bool {
        self.app_hold_over();
        if app.stays() || !self.app_may_leave() || !app.to_background() {
            return false;
        }
        app.silence();
        app.pages().left();
        app.drop_input();
        self.app_left(now_ms);
        true
    }

    /// The UI's part of [`Ui::app_leave`].
    pub(crate) fn app_left(&mut self, now_ms: u32) {
        let Some((app, name)) = self.app.as_ref().map(|a| (a.app, name_of(&a.name))) else {
            return;
        };
        self.app_uncovers(now_ms);
        let c = &mut self.apps.card;
        c.kept = Some(Kept {
            app,
            name: name.clone(),
        });
        c.ends.retain(|(id, _)| *id != app.run.id);
        c.notice = Some(BackNotice::Left(name));
        self.apps.rebuild();
        self.apps.focus_first();
        self.card_page_follow();
        self.back_notice();
        self.force_full = true;
        self.refresh();
    }

    /// This run, which is in the background, has the screen again: the page that comes before an app is
    /// drawn, and for a full-screen app its notice too, as when it opened. It may draw when
    /// [`Ui::app_notice_over`] says so. Returns whether it is so: another run changes nothing.
    pub fn app_returned(&mut self, run: AppRun, now_ms: u32) -> bool {
        let Some(kept) = self.back_gone(run) else {
            return false;
        };
        self.back_no_news(&kept.name);
        self.app_in_front(&kept.name, kept.app, true, now_ms);
        true
    }

    /// This run is over, and why, wherever the UI has it: in front, coming back, or in the background.
    /// Nothing of it is left then, also no page about a message. Another run changes nothing.
    ///
    /// An app that had the screen gives it back, with a page that says why unless there is nothing to say.
    /// Any key, click or touch closes the page. Input is ignored until
    /// [`AFTER_APP_MS`](super::app_page::AFTER_APP_MS) after [`Ui::seen_after_app`]. When the user has closed
    /// one that may run in the background, a toast says that it is closed and not left.
    ///
    /// For an app in the background a toast says it, at once or when the user can see it, and the app's row.
    /// It lights no screen. Call [`Ui::sync`] or [`Ui::tick`] next.
    pub fn app_ended(&mut self, run: AppRun, end: AppEnd<'_>, now_ms: u32) {
        self.set_now(now_ms);
        let front = self.app.as_ref().filter(|a| a.app.run == run);
        let front = front.map(|a| (name_of(&a.name), a.app.background));
        if front.is_some() {
            self.prompt_drop();
        } else {
            self.expire();
        }
        let kept = self.back_gone(run);
        if let Some(kept) = &kept {
            self.back_no_news(&kept.name);
        }
        let end_back = BackEnd::from(end);
        let c = &mut self.apps.card;
        if let Some((name, background)) = front {
            if background && end == AppEnd::User {
                c.notice = Some(BackNotice::Ended(name.clone(), end_back));
            }
            self.app_front_ended(&name, end, now_ms);
        } else if let Some(kept) = kept {
            if end_back.trace().is_some() {
                if c.ends.len() >= ENDS_MAX {
                    c.ends.remove(0);
                }
                c.ends.push((run.id, end_back));
            }
            if end_back.text().is_some() {
                c.notice = Some(BackNotice::Ended(kept.name, end_back));
            }
        }
        self.back_notice();
        self.refresh();
    }

    /// That this app was left is no news any more.
    fn back_no_news(&mut self, name: &str) {
        let c = &mut self.apps.card;
        c.notice.take_if(|n| matches!(n, BackNotice::Left(_)));
        let left = left_title(name);
        self.toast.take_if(|t| t.title == left.as_str());
    }

    /// The app that runs in the background.
    pub fn app_kept(&self) -> Option<&Kept> {
        self.apps.card.kept.as_ref()
    }

    /// This run is not in the background any more; what was known of it, if it was there.
    pub(super) fn back_gone(&mut self, run: AppRun) -> Option<Kept> {
        // The focus goes with the app to its row further down.
        let was = self.apps.key(self.apps.sel);
        let kept = self.apps.card.kept.take_if(|k| k.run() == run)?;
        self.apps.rebuild_from(was);
        self.card_page_follow();
        Some(kept)
    }

    /// Shows what waits to be said, when the user can see it and nothing else is being said. Its time
    /// starts then.
    pub(super) fn back_notice(&mut self) {
        let hidden = !self.screen_on || self.splash || self.fw_sheet_open() || self.app_covers();
        if hidden || self.toast.is_some() {
            return;
        }
        let (title, text, error, ms) = match self.apps.card.notice.take() {
            None => return,
            Some(BackNotice::Left(name)) => (left_title(&name), LEFT_TEXT, false, TOAST_MS),
            Some(BackNotice::Ended(name, end)) => {
                let error = matches!(end, BackEnd::Error | BackEnd::Cause(_));
                let by_user = end == BackEnd::User;
                let ms = if by_user { TOAST_MS } else { FAIL_TOAST_MS };
                (
                    ended_title(&name, end),
                    end.text().unwrap_or_default(),
                    error,
                    ms,
                )
            }
        };
        self.show_toast(None, &title, text, error);
        if let Some(t) = self.toast.as_mut() {
            t.until_ms = self.now_ms.wrapping_add(ms);
        }
    }

    /// Asks the node to bring the app in the background to the front. Not while the user enters something,
    /// as for opening one.
    pub(super) fn back_show(&mut self) {
        let Some(run) = self.apps.card.kept.as_ref().map(Kept::run) else {
            return;
        };
        let saving = matches!(self.apps.card.page, Page::Checking { saving: true, .. });
        if saving || !self.app_may_open() {
            self.show_toast(None, "App not opened", "Finish or close this first.", true);
            return;
        }
        // Another app that is being opened is not opened then: its question would stay under this one.
        self.card_give_up();
        self.apps.card.queue.push(AppCmd::Show(run));
    }

    /// Asks the node to close the app in the background.
    pub(super) fn back_close(&mut self) {
        if let Some(k) = &self.apps.card.kept {
            self.apps.card.queue.push(AppCmd::Close(k.run()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_toast_has_room_for_the_whole_reason_beside_any_name() {
        let ends = [
            BackEnd::User,
            BackEnd::Finished,
            BackEnd::Error,
            BackEnd::Cause(EndCause::TooLong),
            BackEnd::Cause(EndCause::NoMemory),
            BackEnd::Cause(EndCause::WifiOn),
            BackEnd::Cause(EndCause::NeededScreen),
            BackEnd::Cause(EndCause::Pairing),
        ];
        for name in [
            "A",
            "Tracker",
            "Weather Station Dash Pro",
            "WWWWWWWWWWWWWWWWWWWWWWWW",
        ] {
            let left = (left_title(name), LEFT_TEXT);
            let ended = ends.map(|e| (ended_title(name, e), e.text().expect("words")));
            for (title, text) in core::iter::once(left).chain(ended) {
                let t = text::width(&Face::BodyBold.font(), &title);
                let w = t + TOAST_GAP + text::width(&Face::Small.font(), text);
                assert!(t <= TOAST_TITLE_W && w <= TOAST_W, "{title} {text}: {w}");
                assert!(title.len() <= crate::model::NAME_MAX, "{title}");
                assert!(text.len() <= 48, "{text}");
            }
        }
        assert_eq!(left_title("Tracker"), "Left \"Tracker\"");
        let long = ended_title("Weather Station Dash Pro", BackEnd::User);
        assert_eq!(long, "\"Weather Statio\u{2026}\" closed");
    }

    #[test]
    fn the_row_ends_the_sentence_that_the_toast_begins() {
        let trace = |e: BackEnd| e.trace().map(|s| String::from(s.as_str()));
        let says = |e, s: &str| assert_eq!(trace(e).as_deref(), Some(s));
        says(BackEnd::Error, "Closed: it had an error.");
        says(BackEnd::Finished, "Closed: it ended by itself.");
        says(
            BackEnd::Cause(EndCause::TooLong),
            "Closed: it took too long to answer.",
        );
        says(
            BackEnd::Cause(EndCause::NoMemory),
            "Closed: it ran out of memory.",
        );
        says(
            BackEnd::Cause(EndCause::WifiOn),
            "Closed: WiFi was turned on.",
        );
        says(
            BackEnd::Cause(EndCause::NeededScreen),
            "Closed: the screen was needed.",
        );
        assert_eq!(trace(BackEnd::User), None);
        assert_eq!((trace(BackEnd::Quiet), BackEnd::Quiet.text()), (None, None));
    }
}
