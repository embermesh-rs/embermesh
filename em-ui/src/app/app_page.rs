//! What the UI has to do with a running app that has the whole screen, and the page that says why
//! an app ended. (An app here is a program the user runs; the pages of the Apps section are
//! [`crate::screens::apps`].)
//!
//! An app opens only when the user is not entering anything ([`Ui::app_may_open`]), and has the
//! screen from then on ([`Ui::app_started`]). Until it shows a picture the UI draws a plain page
//! with its name, so that the user knows whose the screen is. Then the firmware draws the app's
//! picture instead of the UI and hands the input to the app. The UI goes on reading the node, but
//! counts nothing as seen, and keeps the screen's timeout: the firmware reports each input with
//! [`Ui::app_input`], and closes the app when [`Ui::app_must_yield`] says that the UI has something
//! to ask. When the app is gone it calls [`Ui::app_ended`].
//!
//! An app that may use the whole screen can draw anything there, also what looks like a page of the
//! device. Nothing here prevents that: the user has to know it when they allow an app the screen.

use alloc::string::String;

use embedded_graphics_core::pixelcolor::Rgb565;
use embedded_graphics_core::pixelcolor::raw::RawU16;

use super::Ui;
use crate::canvas::Canvas;
use crate::geom::Rect;
use crate::input::{InputEvent, Key};
use crate::model::UiNode;
#[cfg(feature = "apps")]
use crate::model::{AppRun, Perms};
use crate::paint::Paint;
use crate::screens::apps::Open;
use crate::screens::chat::Focus;
use crate::screens::overlay::TOAST_MS;
use crate::text::{self, Face};
use crate::theme::{self, BG, CONTENT, HEADER, HINT, TEXT, TEXT2};
use crate::widgets;

/// How an app ended, for the user.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AppEnd<'a> {
    /// As expected, or for a reason the user knows, such as another app they have opened: nothing is said.
    Quiet,
    /// The user closed it.
    User,
    /// It ended by itself, without an error.
    Finished,
    /// With an error. The text is the app's own and is shown as such.
    Error(&'a str),
    /// The device ended it.
    Cause(EndCause),
}

/// Why the device ended an app, for the page that says so.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EndCause {
    /// It did not answer within its time.
    TooLong,
    /// It used all its memory.
    NoMemory,
    /// WiFi was turned on, and the memory is WiFi's.
    WifiOn,
    /// Something of the device needed the screen.
    NeededScreen,
    /// A phone is being paired, and the user may have to look up the PIN.
    Pairing,
}

impl EndCause {
    /// What the page says.
    pub fn text(self) -> &'static str {
        match self {
            EndCause::TooLong => "It took too long to answer.",
            EndCause::NoMemory => "It ran out of memory.",
            EndCause::WifiOn => "WiFi was turned on. Apps cannot run with it.",
            EndCause::NeededScreen => "The device needed the screen.",
            EndCause::Pairing => "A phone is pairing.",
        }
    }

    /// What the title says of the app: it `stopped` of itself, or the device closed it.
    fn what(self) -> &'static str {
        match self {
            EndCause::TooLong | EndCause::NoMemory => "stopped",
            EndCause::WifiOn | EndCause::NeededScreen | EndCause::Pairing => "was closed",
        }
    }
}

/// The page that says why an app ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AppPage {
    title: String,
    /// The source line of an error (`main.lua, line 3`).
    place: Option<String>,
    text: String,
    /// The text is the app's.
    quoted: bool,
}

/// An app that gets the screen, and what of the owner's approval counts for the UI. `AppApi::shown` makes
/// it, so that every part of the device has the same answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Shown {
    /// Which run of which app.
    #[cfg(feature = "apps")]
    pub run: AppRun,
    /// It takes the whole screen: the notice about it comes first.
    pub fullscreen: bool,
    /// It goes on when the user leaves it.
    pub background: bool,
}

impl Shown {
    /// What the owner's approval of this run says.
    #[cfg(feature = "apps")]
    pub(crate) fn new(run: AppRun, perms: Perms) -> Self {
        Self {
            run,
            fullscreen: perms.has(Perms::FULLSCREEN),
            background: perms.has(Perms::BACKGROUND),
        }
    }

    /// An app without any permission, for tests and pictures.
    #[cfg(any(test, feature = "sim"))]
    pub(crate) fn plain() -> Self {
        Self {
            #[cfg(feature = "apps")]
            run: crate::sim_shelf::app_run("GAME"),
            fullscreen: false,
            background: false,
        }
    }
}

/// The app that has the screen.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Running {
    pub(super) app: Shown,
    /// Its name, as the owner allowed it.
    pub(super) name: String,
    title: String,
    /// When it started, or came back, ms.
    since: u32,
    /// It was in the background before.
    returned: bool,
    /// The trackball is held, and the page says what that does.
    held: Option<HeldPage>,
}

/// The page about the held trackball.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct HeldPage {
    /// Letting go leaves the app.
    leaves: bool,
    /// Up since then, ms. The notice before a full-screen app stands still from here on.
    since: u32,
}

/// How long the notice before a full-screen app stays up, ms: long enough to read that the hold of
/// the trackball ends the app, before the app draws on the whole screen.
pub const NOTICE_MS: u32 = 1_200;

/// For how long after an app the UI ignores the input, from when it is seen again: the user may
/// still be typing into the app (as long as [`crate::screens::fwsheet::GUARD_MS`]).
pub const AFTER_APP_MS: u32 = 1_500;
/// A key that was ignored and comes again within this time is held down, and still ignored.
const HELD_KEY_MS: u32 = 700;

/// What is left of an app that is gone.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct AfterApp {
    guard: Guard,
    /// The last key that was ignored, and when.
    key: Option<(Key, u32)>,
    /// The inputs ignored so far, wrapping.
    ignored: u32,
    /// The chat under the app, or under the page about it, is to be read when it is seen again.
    read: bool,
}

/// Whether the input is ignored.
#[derive(Clone, Copy, Debug, Default)]
enum Guard {
    /// No.
    #[default]
    Off,
    /// Yes: the UI was not seen since the app.
    Unseen,
    /// The UI is seen since this time (ms).
    Since(u32),
}

/// The most text of an app the page keeps, bytes: more than fits on it.
const TEXT_MAX: usize = 512;
/// The most of an app's name the page keeps, bytes.
const NAME_MAX: usize = 64;

/// The start of `s`, at most `max` bytes.
fn start_of(s: &str, max: usize) -> &str {
    &s[..s.floor_char_boundary(max)]
}

/// An app's name as part of the device's own text: in quotes, which it cannot end itself.
pub(crate) fn quoted(name: &str) -> String {
    alloc::format!("\"{}\"", start_of(name, NAME_MAX).replace('"', "'"))
}

/// The most characters of an app's name in a toast and on the page about the held trackball.
pub(crate) const SHORT_MAX: usize = 14;

/// Like [`quoted`], cut to so many characters, with an ellipsis inside the quotes.
pub(crate) fn short_to(name: &str, max: usize) -> String {
    let mut out: String = name.chars().take(max).collect();
    if out.len() < name.len() {
        out.truncate(out.trim_end().len());
        out.push('\u{2026}');
    }
    quoted(&out)
}

/// Splits `file.lua:3: message` into the place and the message.
fn split_place(s: &str) -> Option<(&str, &str, &str)> {
    let (file, rest) = s.split_once(':')?;
    let (line, message) = rest.split_once(':')?;
    let ok = file.ends_with(".lua")
        && !line.is_empty()
        && line.len() <= 7
        && line.bytes().all(|b| b.is_ascii_digit());
    ok.then(|| (file, line, message.trim_start()))
}

impl AppPage {
    /// The page for `end`, if it has one.
    fn new(name: &str, end: AppEnd<'_>) -> Option<Self> {
        let name = quoted(name);
        let (what, text, quoted) = match end {
            AppEnd::Quiet | AppEnd::User | AppEnd::Finished => return None,
            AppEnd::Error(t) => ("stopped", t, true),
            AppEnd::Cause(c) => (c.what(), c.text(), false),
        };
        Some(Self::with(&name, what, text, quoted))
    }

    /// The page for the app `name`, which is in quotes already: `what` happened to it, and why.
    fn with(name: &str, what: &str, text: &str, quoted: bool) -> Self {
        let place = split_place(text).filter(|_| quoted);
        let message = place.map_or(text, |p| p.2);
        Self {
            title: alloc::format!("{name} {what}"),
            place: place.map(|(file, line, _)| alloc::format!("{file}, line {line}")),
            text: start_of(message, TEXT_MAX).into(),
            quoted,
        }
    }

    /// Paints the page over everything under the status bar.
    pub(super) fn paint(&self, p: &mut Paint<'_, '_>) {
        paint_title(p, &self.title);
        p.cell(
            CONTENT,
            |h| {
                h.str(&self.text)
                    .str(self.place.as_deref().unwrap_or(""))
                    .bool(self.quoted);
            },
            |c| self.paint_text(c),
        );
        paint_hint(p, "Any key: back");
    }

    fn paint_text(&self, c: &mut Canvas<'_>) {
        c.fill_rect(CONTENT, BG);
        let mut y = i32::from(CONTENT.y) + 6;
        let line = |c: &mut Canvas<'_>, y: &mut i32, face: Face, s: &str, color: Rgb565| {
            let h = i32::from(face.font().line_height()) + 2;
            widgets::label(c, face, 8, *y, h, 304, s, color);
            *y += h;
        };
        if self.quoted {
            line(c, &mut y, Face::Small, "The app's message:", TEXT2);
        }
        if let Some(place) = &self.place {
            line(c, &mut y, Face::BodyBold, place, theme::CONTACTS);
        }
        let font = Face::Body.font();
        let h = i32::from(font.line_height()) + 2;
        let rows = (i32::from(CONTENT.y) + i32::from(CONTENT.h) - 2 - y) / h;
        let mut row = 0;
        text::wrap(&font, &self.text, 304, &mut |range| {
            row += 1;
            if row < rows {
                line(c, &mut y, Face::Body, &self.text[range], TEXT);
            } else if row == rows {
                // The last line that fits takes the rest, cut with an ellipsis.
                line(c, &mut y, Face::Body, &self.text[range.start..], TEXT);
            }
        });
    }
}

impl Running {
    /// Paints the page that is up until the app shows a picture, under the status bar.
    pub(super) fn paint(&self, p: &mut Paint<'_, '_>) {
        paint_title(p, &self.title);
        if let Some(held) = self.held {
            paint_held(p, &self.title, held.leaves);
            return;
        }
        let fullscreen = self.app.fullscreen;
        let state = if self.returned {
            "Returning..."
        } else {
            "Opening..."
        };
        let notice = if self.app.background {
            NOTICE_LEAVE
        } else {
            NOTICE
        };
        p.cell(
            CONTENT,
            |h| {
                h.str(WAITING).bool(fullscreen).str(state).str(notice);
            },
            |c| {
                c.fill_rect(CONTENT, BG);
                let y = i32::from(CONTENT.y) + 6;
                let h = i32::from(Face::Body.font().line_height()) + 2;
                if fullscreen {
                    widgets::label(c, Face::Body, 8, y, h, 304, state, TEXT);
                    let font = Face::Body.font();
                    let mut at = y + h;
                    text::wrap(&font, notice, 304, &mut |range| {
                        widgets::label(c, Face::Body, 8, at, h, 304, &notice[range], TEXT);
                        at += h;
                    });
                } else {
                    widgets::label(c, Face::Body, 8, y, h, 304, WAITING, TEXT2);
                }
            },
        );
        // It shows nothing yet, so Bksp cannot be meant for it.
        let hint = if self.app.background {
            HINT_LEAVE
        } else {
            HINT_HOLD
        };
        paint_hint(p, hint);
    }

    /// Whether the notice that comes before a full-screen app is up at `now_ms`.
    fn in_notice(&self, now_ms: u32) -> bool {
        let now = self.held.map_or(now_ms, |h| h.since);
        self.app.fullscreen && now.wrapping_sub(self.since) < NOTICE_MS
    }
}

/// Paints what the held trackball does, in place of the app: words only, and nothing to press.
fn paint_held(p: &mut Paint<'_, '_>, title: &str, leaves: bool) {
    let (head, lines) = held_text(title.trim_matches('"'), leaves);
    p.cell(
        CONTENT,
        |h| {
            h.str(head).str(&lines[0]).str(&lines[1]);
        },
        |c| {
            c.fill_rect(CONTENT, BG);
            c.fill_rect(HELD, theme::SURFACE);
            widgets::outline(c, HELD, theme::APPS);
            let (x, w) = (i32::from(HELD.x) + 12, i32::from(HELD.w) - 24);
            let mut y = i32::from(HELD.y) + 10;
            widgets::label(c, Face::BodyBold, x, y, 24, w, head, TEXT);
            y += 28;
            for line in &lines {
                widgets::label(c, Face::Body, x, y, 20, w, line, TEXT);
                y += 20;
            }
        },
    );
    paint_hint(p, "");
}

/// The sheet of [`paint_held`].
const HELD: Rect = Rect::new(12, 84, 296, 88);

/// The words of [`paint_held`]: the title, and two lines. A long name is cut until its line fits.
pub(crate) fn held_text(name: &str, leaves: bool) -> (&'static str, [String; 2]) {
    if !leaves {
        let stays = "Let go, and the app stays open.".into();
        let closes = "It closes after 2 seconds.".into();
        return ("Keep holding to close", [stays, closes]);
    }
    let mut chars = SHORT_MAX;
    let runs = loop {
        let line = alloc::format!("{} keeps running.", short_to(name, chars));
        if chars <= 1 || text::width(&Face::Body.font(), &line) <= u32::from(HELD.w) - 24 {
            break line;
        }
        chars -= 1;
    };
    (
        "Let go to leave",
        [runs, "Keep holding to close it.".into()],
    )
}

/// What the page of an app says that has not drawn yet, or not since the screen was dark.
const WAITING: &str = "Waiting for the app to draw.";

/// What the user reads about saved data that was damaged. It fits a toast.
pub(crate) const DAMAGED: (&str, &str) = ("Data damaged", "An older copy may be in use.");

/// How the user closes an app: the hint line of its pages.
pub(crate) const HINT_HOLD: &str = "Hold the trackball for 2 s or press Shift+$ to close";

/// The same for an app that goes on when the user leaves it, where Bksp leaves it.
pub(crate) const HINT_LEAVE: &str = "Bksp leaves   Hold ball 2 s or Shift+$ closes";

/// The same where Bksp does something else: it goes back a page, or deletes.
pub(crate) const HINT_LEAVE_BALL: &str = "Hold trackball: 1 s leaves, 2 s closes. Shift+$ closes";

/// What the page says before a full-screen app takes the screen.
pub(crate) const NOTICE: &str = "Hold the trackball 2 seconds to close.";

/// The same for an app that goes on when the user leaves it.
pub(crate) const NOTICE_LEAVE: &str = "Hold the trackball 1 second to leave, 2 to close.";

fn paint_title(p: &mut Paint<'_, '_>, title: &str) {
    p.cell(
        HEADER,
        |h| {
            h.str(title);
        },
        |c| {
            c.fill_rect(HEADER, theme::SURFACE);
            let (y, h) = (i32::from(HEADER.y), i32::from(HEADER.h));
            widgets::label(c, Face::BodyBold, 8, y, h, 304, title, TEXT);
        },
    );
}

fn paint_hint(p: &mut Paint<'_, '_>, text: &'static str) {
    p.cell(
        HINT,
        |h| {
            h.str(text);
        },
        |c| {
            c.fill_rect(HINT, theme::SURFACE);
            let (y, h) = (i32::from(HINT.y), i32::from(HINT.h));
            widgets::label(c, Face::Small, 8, y, h, 304, text, TEXT2);
        },
    );
}

impl Ui {
    /// Whether an app may take the screen now: not while the user enters something or a sheet
    /// waits for an answer, because the next keys are meant for that.
    pub fn app_may_open(&self) -> bool {
        let form = matches!(&self.apps.open, Some(Open::Firmware(f)) if f.form.is_some());
        let compose = self
            .chat
            .as_ref()
            .is_some_and(|c| c.focus == Focus::Compose || !c.compose.is_empty());
        // A filter that was typed in a list on the screen: the next keys go on with it.
        let filter = self
            .section()
            .filter(|s| s.is_list())
            .is_some_and(|s| !self.lists[s.list_index()].filter.is_empty());
        !(self.splash
            || self.edit.is_some()
            || form
            || compose
            || filter
            || self.quick.is_some()
            || self.sheet.is_some()
            || self.fw_sheet_open()
            || self.pass.active
            || self.app.is_some())
    }

    /// An app did not open, because [`Ui::app_may_open`] said no: tells the user without getting in
    /// the way of what they are entering.
    pub fn app_put_off(&mut self, now_ms: u32) {
        self.set_now(now_ms);
        self.show_toast(None, "App not opened", "Finish or close this first.", true);
        self.refresh();
    }

    /// The app that has just started goes on from an older copy of its saved data, because some of it was
    /// damaged. The user reads it when the app is gone.
    pub fn app_data_damaged(&mut self, now_ms: u32) {
        self.set_now(now_ms);
        self.show_toast(None, DAMAGED.0, DAMAGED.1, true);
        self.refresh();
    }

    /// The app `name` has the screen from now on, until [`Ui::app_ended`]. Whatever was held or touched is
    /// let go. For an app that takes the whole screen the page says how to end it, and the app may draw only
    /// when [`Ui::app_notice_over`] says yes: the owner reads the notice before an app that can look like
    /// anything takes the screen.
    pub fn app_started(&mut self, name: &str, app: Shown, now_ms: u32) {
        self.app_in_front(name, app, false, now_ms);
    }

    /// An app has the screen: it starts, or it has `returned` from the background.
    pub(super) fn app_in_front(&mut self, name: &str, app: Shown, returned: bool, now_ms: u32) {
        self.set_now(now_ms);
        self.last_input_ms = now_ms;
        self.gesture = None;
        self.hold = None;
        self.shade = None;
        self.app_page = None;
        self.after_app.guard = Guard::Off;
        self.after_app.key = None;
        self.app = Some(Running {
            app,
            name: name.into(),
            title: quoted(name),
            since: now_ms,
            returned,
            held: None,
        });
        self.force_full = true;
        self.refresh();
    }

    /// Whether the app that has the screen may draw: always, unless it takes the whole screen and the
    /// notice has been up for less than [`NOTICE_MS`].
    pub fn app_notice_over(&self, now_ms: u32) -> bool {
        self.app.as_ref().is_none_or(|a| !a.in_notice(now_ms))
    }

    /// The trackball has been held in the app for [`LEAVE_MS`](super::back_rules::LEAVE_MS): the page
    /// that this module draws takes the app's place, and says what letting go and holding on do.
    /// `leaves` is what the press can do; the page says so only when the app
    /// [may be left](Ui::app_may_leave). Returns whether the page is up: it does not come over the page about
    /// a message, nor on a dark screen. It does come over the notice of a full-screen app, which goes on
    /// where it was when the trackball is let go.
    ///
    /// While it is up no input is the app's. Take it away with [`Ui::app_hold_over`] when the trackball is
    /// let go.
    #[cfg(feature = "apps")]
    pub fn app_held(&mut self, leaves: bool, now_ms: u32) -> bool {
        self.set_now(now_ms);
        self.expire();
        let asks = self.prompt.is_some();
        let Some(app) = self.app.as_mut() else {
            return false;
        };
        if asks || !self.screen_on {
            return false;
        }
        app.held = Some(HeldPage {
            leaves: leaves && app.app.background,
            since: now_ms,
        });
        self.last_input_ms = now_ms;
        self.force_full = true;
        self.refresh();
        true
    }

    /// The page of [`Ui::app_held`] is up.
    pub fn app_hold_shown(&self) -> bool {
        self.app.as_ref().is_some_and(|a| a.held.is_some())
    }

    /// The trackball is let go, or the press has come to nothing: takes that page away. Returns whether it
    /// was up. The app is then to show its picture again.
    pub fn app_hold_over(&mut self) -> bool {
        let now = self.now_ms;
        let Some((app, page)) = self
            .app
            .as_mut()
            .and_then(|a| a.held.take().map(|page| (a, page)))
        else {
            return false;
        };
        // The time under the page does not count as time to read what lay under it.
        app.since = app.since.wrapping_add(now.wrapping_sub(page.since));
        self.force_full = true;
        self.refresh();
        true
    }

    /// Whether the user can leave the app that has the screen now: the owner has allowed it to go on, and no
    /// page asks about a message of it.
    #[cfg(feature = "apps")]
    pub fn app_may_leave(&self) -> bool {
        self.prompt.is_none() && self.app.as_ref().is_some_and(|a| a.app.background)
    }

    /// When [`Ui::app_notice_over`] turns true, if it is not yet and time alone will do it.
    pub fn app_notice_deadline(&self) -> Option<u32> {
        let a = self.app.as_ref().filter(|a| a.in_notice(self.now_ms))?;
        a.held.is_none().then(|| a.since.wrapping_add(NOTICE_MS))
    }

    /// The UI is on the lit screen: what follows an app counts from the first call after it.
    pub fn seen_after_app(&mut self, now_ms: u32) {
        if matches!(self.after_app.guard, Guard::Unseen) {
            self.after_app.guard = Guard::Since(now_ms);
        }
    }

    /// How many inputs the UI ignored because an app had ended right before, wrapping.
    pub fn ignored_after_app(&self) -> u32 {
        self.after_app.ignored
    }

    /// Whether an input is ignored because the user may not have noticed yet that the app is gone.
    /// One that wakes the screen is not: it does nothing else.
    pub(super) fn ignores_after_app(&mut self, ev: InputEvent) -> bool {
        if !self.screen_on {
            return false;
        }
        let now = self.now_ms;
        let key = match ev {
            InputEvent::Key(k) => Some(k),
            _ => None,
        };
        let ignored = match self.after_app.guard {
            Guard::Off => return false,
            Guard::Unseen => true,
            Guard::Since(at) if now.wrapping_sub(at) < AFTER_APP_MS => true,
            Guard::Since(_) => self
                .after_app
                .key
                .is_some_and(|(k, at)| key == Some(k) && now.wrapping_sub(at) < HELD_KEY_MS),
        };
        if ignored {
            self.after_app.key = key.map(|k| (k, now)).or(self.after_app.key);
            self.after_app.ignored = self.after_app.ignored.wrapping_add(1);
            self.last_input_ms = now;
            // A finger that goes down now does nothing when it moves or lifts later either.
            self.gesture = None;
        } else if key.is_some() {
            // Another key, or the same one pressed again. What is not a key says nothing about one
            // that is held.
            self.after_app.guard = Guard::Off;
            self.after_app.key = None;
        }
        ignored
    }

    /// Marks what came into the open chat while an app or its page lay over it as read, once: when
    /// the chat is uncovered. If the screen is dark then, that waits for the user, as always.
    pub(super) fn read_uncovered(&mut self, node: &mut dyn UiNode) {
        if self.chat_covered() || !core::mem::take(&mut self.after_app.read) || !self.screen_on {
            return;
        }
        if let Some(chat) = self.chat.as_mut().filter(|c| c.pinned())
            && chat.new_count > 0
        {
            chat.new_count = 0;
            node.mark_read(chat.conv);
        }
    }

    /// The app `name` did not open, for this reason: draws the whole screen again, with a page that says so.
    /// Any key, click or touch closes the page. Call [`Ui::sync`] or [`Ui::tick`] next.
    pub fn app_not_opened(&mut self, name: &str, why: &'static str, now_ms: u32) {
        let page = AppPage::with(&quoted(name), "did not open", why, false);
        self.app_gone(Some(page), now_ms);
    }

    /// The app that had the screen is gone: draws the whole screen again, with a page that says why unless
    /// there is nothing to say. Any key, click or touch closes the page. The screen's timeout starts anew,
    /// and so does the time of a toast that came meanwhile. If an app had the screen, input is ignored until
    /// [`AFTER_APP_MS`] after [`Ui::seen_after_app`].
    pub(crate) fn app_front_ended(&mut self, name: &str, end: AppEnd<'_>, now_ms: u32) {
        self.app_gone(AppPage::new(name, end), now_ms);
    }

    fn app_gone(&mut self, page: Option<AppPage>, now_ms: u32) {
        self.app_uncovers(now_ms);
        self.app_page = page;
        if self.app_page.is_some() {
            self.shade = None;
        }
        self.force_full = true;
        self.refresh();
    }

    /// The UI has the screen again: what was held or touched is let go, the timeouts start anew, and if an
    /// app had the screen, input is ignored at first.
    pub(super) fn app_uncovers(&mut self, now_ms: u32) {
        self.set_now(now_ms);
        self.last_input_ms = now_ms;
        self.gesture = None;
        self.hold = None;
        if self.app.take().is_some() {
            self.after_app.guard = Guard::Unseen;
            self.after_app.key = None;
        }
        self.after_app.read = true;
        if let Some(t) = self.toast.as_mut() {
            t.until_ms = now_ms.wrapping_add(TOAST_MS);
            t.shown_ms = now_ms;
        }
    }

    /// The user did something while an app has the screen. Restarts the screen's timeout. Returns
    /// whether the app gets the input: one that only woke the screen is not for it.
    pub fn app_input(&mut self, node: &mut dyn UiNode, now_ms: u32) -> bool {
        self.set_now(now_ms);
        self.expire();
        self.last_input_ms = now_ms;
        let lit = self.screen_on;
        if !lit {
            self.wake(node);
        }
        self.refresh();
        lit
    }

    /// The UI has something to show that cannot wait for an app to end: a decision about an update
    /// that runs out, or the words of a backup.
    pub fn app_must_yield(&self) -> bool {
        self.fw_sheet_open() || self.pass.active
    }

    /// The title and the text of the page about an ended app, for tests.
    #[cfg(all(test, feature = "apps"))]
    pub(crate) fn app_page_text(&self) -> Option<(&str, &str)> {
        self.app_page
            .as_ref()
            .map(|p| (p.title.as_str(), p.text.as_str()))
    }

    /// The page about an ended app is up.
    pub fn app_page_open(&self) -> bool {
        self.app_page.is_some()
    }

    /// Whether an input goes to the page about an ended app, and so closes it: what lies over the
    /// page comes first.
    pub(super) fn close_app_page(&mut self) -> bool {
        self.sheet.is_none() && !self.pass.active && self.app_page.take().is_some()
    }
}

/// Draws a line of an app's text with its top left corner at `x`, `y` into `pic`, a picture of the
/// whole screen (RGB565, big-endian). Returns the region it may have changed. Any text and any
/// position will do; control characters show as spaces.
pub fn draw_app_text(pic: &mut [u8], x: i32, y: i32, s: &str, color: u16) -> Option<Rect> {
    let font = Face::Body.font();
    let baseline = y.saturating_add(i32::from(font.size()));
    let mut canvas = Canvas::new(Rect::SCREEN, pic);
    let end = text::draw(
        &mut canvas,
        &font,
        x,
        baseline,
        s,
        Rgb565::from(RawU16::new(color)),
    );
    if end == x {
        return None;
    }
    // Some glyphs reach a little over their advance boxes.
    let (left, right) = (x.saturating_sub(3), end.saturating_add(3));
    let top = baseline.saturating_sub(i32::from(font.ascent()) + 1);
    let bottom = baseline.saturating_add(i32::from(font.descent()) + 1);
    let on = |v: i32, max: u16| u16::try_from(v.clamp(0, i32::from(max))).unwrap_or(max);
    let (l, r) = (on(left, crate::geom::WIDTH), on(right, crate::geom::WIDTH));
    let (t, b) = (
        on(top, crate::geom::HEIGHT),
        on(bottom, crate::geom::HEIGHT),
    );
    (l < r && t < b).then(|| Rect::new(l, t, r - l, b - t))
}
