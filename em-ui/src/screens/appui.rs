//! The ready-made widgets of a Lua app that has no full-screen permission: a page of items, a dialog
//! over it, and the bar and hint line the firmware puts around them. (`ui.page`, `ui.dialog` and
//! `ui.value`, operations `0x0101` to `0x0103`; design 7.4 and the UX document, section 7.)
//!
//! The app describes a page, the firmware lays it out in one column, draws it, scrolls it, and
//! tells the app what the user did. The app has no say in layout, colour or face, and cannot reach
//! the bar, the hint line or the rest of the device's screen.
//!
//! # The interface
//!
//! One [`AppUi`] lives with one running app. The dispatcher (`AppApi::serve`) and `app_screen` in the
//! firmware call:
//!
//! | who | call | when |
//! |---|---|---|
//! | dispatcher | [`AppUi::set_page`] | operation `0x0101`; the result is the status of the reply |
//! | dispatcher | [`AppUi::set_dialog`] | operation `0x0102` |
//! | dispatcher | [`AppUi::value`] | operation `0x0103` |
//! | dispatcher | [`AppUi::clear`] | the app showed a picture (`gfx.present`), which ends both |
//! | `app_screen` | [`AppUi::grabs_input`] | before each input: `true` means [`AppUi::input`] gets it, and `input.on` nothing |
//! | `app_screen` | [`AppUi::input`] | each key, trackball or touch event, with the time |
//! | `app_screen` | [`AppUi::take_event`] | after `input` and each turn, until `None`: hand each [`UiEvent`] to the app |
//! | `app_screen` | [`AppUi::let_go`] | the device asks the user something over the app |
//! | `app_screen` | [`AppUi::set_leaves`] | once, for an app that may run in the background |
//! | `app_screen` | [`AppUi::left`], [`AppUi::returned`] | the user has left the app, or is back |
//! | `app_screen` | [`AppUi::paint`] | to collect cells and to draw them (see [`crate::paint`]) |
//! | `app_screen` | [`AppUi::take_redraw`] | whether anything shown changed since it last said `true` |
//!
//! `input` returns [`Outcome::Close`] when the user asked to end the app quietly (Bksp with no field
//! focused and no `back` function): the firmware then closes it as it does for the 2 s trackball
//! hold. For an app that may run in the background it is [`Outcome::Leave`] instead, which the `Leave`
//! box of the bar gives too: the app goes on without the screen.
//!
//! What is painted: with a page, or with a dialog and no full-screen permission, the whole screen
//! below the status bar: the bar ([`HEADER`]), the page or an empty body ([`CONTENT`]), the dialog
//! and the hint line ([`HINT`]). With a dialog over a picture of a full-screen app, only the panel
//! of the dialog, which lies over what the firmware drew before. With neither, nothing. Every cell
//! is clipped to its own rectangle, and the cells of the page and the dialog lie inside `CONTENT`,
//! so nothing the app sends can reach the bar or the hint line.
//!
//! # What the user sees and does
//!
//! - The page is one column. It scrolls as a whole, with a scrollbar when it is taller than the
//!   180 px the app has. Labels wrap; a list shows one 30 px row per entry and is focusable row by
//!   row.
//! - Up and Down (keys of the trackball) move the focus to the next field, button or row. A press
//!   scrolls first when that is not yet in view, so a long label between two buttons is passed, not
//!   jumped over. Enter or a click acts: a button fires `on_click`, a field `on_enter`, a row
//!   `on_pick(row)`.
//! - Typing goes to the focused field at its end (printable ASCII; the keyboard has no more), up to
//!   `max`. Bksp erases in a field. With no field focused it runs the page's `back` (item 254), or,
//!   when there is none, closes the app ([`Outcome::Close`]) or leaves it ([`Outcome::Leave`]). With a
//!   dialog open it does nothing.
//! - Touch: a tap on an item acts, a vertical drag scrolls, and a tap that began on one item and
//!   ended on another does nothing. Touches in the bar, on the hint line and on the scrollbar do
//!   nothing, except that a tap on the bar's `Leave` box leaves the app, also with a dialog open. The
//!   box is there for apps that may run in the background only.
//! - A dialog is modal. Its first button has the focus. Up, Down, Left and Right move it, Enter
//!   picks. It ignores Enter and touch for [`DIALOG_GUARD_MS`] after it appears (design addition):
//!   a key held down by the user while the app opens it would else pick the default button. The
//!   panel starts with the line `From "Name"` and the `App` tag, and the app cannot change either.
//! - Hint line: "Hold the trackball for 2 s or press Shift+$ to close", or how to leave and to close; while a field has the focus:
//!   "Typing goes to the app. Never type a PIN."
//!
//! # Replacing a page
//!
//! A new page replaces the page and the dialog, and drops events not yet taken (they are for what
//! is gone; the runtime would drop them too, by their page number). It is atomic: when the request
//! is refused the old page stays. The focus stays on the item with the same `id`, on the same row of
//! a list, with the scroll position; otherwise it goes to the first field, button or row, with the
//! page at the top, and if that one is not in view there, to none until the user presses Down. What
//! the user typed is kept: a field with the same `id` as one on the old page, whose request gives
//! no `text` (absent or nil), keeps the text that field holds now (the cursor is always at its
//! end), cut to the new `max` if that is smaller. When the request gives `text`, even the empty
//! one, that replaces it.
//!
//! # The wire form this module assumes
//!
//! Section 7.2 gives the encoding ([`em_appkit::value`]), section 7.4 the operations, and the C side
//! (`em-lua/csrc/api.c`, `host.rs`, unfinished when this was written) the shape below. Every point
//! here is a guess to compare, and the tests in `appui/tests.rs` have the byte vectors.
//!
//! 1. **`ui.page`**: the request is one array of 3: the page's number (integer, 1 to 255), whether
//!    there is a `back` function (bool; nil counts as false), and an array of items. An array of any
//!    other count, a number outside 1..=255, or bytes left after the array is refused.
//! 2. **An item** is a map. `kind` is a string: `"label"`, `"field"`, `"button"` or `"list"`.
//!    Fields that may follow, in any order, each at most once: `id` (string, 1 to 32 bytes), `text`
//!    (string), `style` (string `"normal"`, `"small"` or `"bold"`), `max` (integer), `items` (array
//!    of strings), and one handler flag, `on_enter` for a field, `on_click` for a button, `on_pick`
//!    for a list, each a bool (only `true` is sent). A key that is not in this list is skipped, so
//!    that the C side may add one. A key of a known name with a value of another type is refused,
//!    also on an item for which it means nothing. A missing `text` is the empty text.
//! 3. **Item numbers** in events are the position in the array from 1 (so at most 30 here, the C code
//!    allows 253), the row of a list from 1, and `arg` 0 for anything else. `back` is item 254. A
//!    dialog is item 255 with the button from 1 in `arg`, and it is sent also when the app gave no
//!    `on_pick`, because the app waits for it. An item with no handler flag sends no event.
//! 4. **`ui.dialog`**: the request is one array of 3: the number (1 to 255), the text (string; nil is
//!    the empty text) and the array of 1 to 3 button names (strings).
//! 5. **`ui.value`**: [`AppUi::value`] takes the bytes of the id; the dispatcher decodes the request
//!    `[id]` itself. The result is the field's text now, `None` for no such field (`"not found"`).
//! 6. **Refusals**: the types and shapes above are [`Refused::BadArgument`] (status 2, which raises
//!    an error in the app, with a message naming nothing: the dispatcher may add one). A text,
//!    name, list or page beyond a limit below is [`Refused::TooBig`] (status 4, `nil, "too big"`).
//!    Without memory for it, it is [`Refused::NoMemory`] (status 5, `nil, "full"`).
//!    Nothing is cut: the user sees exactly what the app wrote, or the request is refused.
//!    Text is counted in characters after [`crate::text::plain`]'s replacements.
//! 7. **Depth**: items need the array of the call (1), the items (2), an item (3) and a list's
//!    `items` (4): exactly `DEPTH_MAX`.
//!
//! # Limits
//!
//! | what | limit | beyond |
//! |---|---|---|
//! | items per page | [`PAGE_ITEMS_MAX`] = 30 | too big |
//! | label text | [`LABEL_MAX`] = 200 characters | too big |
//! | field `max` | 1 to [`FIELD_MAX`] = 64 (0 is a bad argument, more too big); default 64 | |
//! | field text | at most its `max` characters | too big |
//! | button text | [`BUTTON_TEXT_MAX`] = 40 characters | too big |
//! | list rows | [`LIST_ROWS_MAX`] = 100, each at most [`ROW_TEXT_MAX`] = 40 characters | too big |
//! | rows of all lists of a page | [`PAGE_ROWS_MAX`] = 200 | too big |
//! | `id` | 1 to [`ID_MAX`] = 32 bytes, unique on the page | bad argument |
//! | dialog text | [`DIALOG_TEXT_MAX`] = 200 characters | too big |
//! | dialog buttons | 1 to [`DIALOG_BUTTONS_MAX`] = 3, each 1 to [`DIALOG_BUTTON_MAX`] = 16 characters | 0: bad argument; more: too big |
//!
//! The firmware's own limits keep layout and painting cheap: the request is at most 8 KiB, wrapping
//! is done once per label, painting touches only what is in view, and a dialog's text is cut with an
//! ellipsis at the room the panel has above its buttons (a dialog never hides its buttons).
//!
//! # Text
//!
//! Everything of the app goes through [`crate::text::plain`]'s rules: bytes that are not UTF-8,
//! control characters (a label and a dialog keep `\n`) and the invisible and direction-changing
//! characters become `?`. The app's name in the bar and in `From "Name"` is quoted, and a quote
//! inside it becomes `'`; when it is too long it is cut inside the quotes.
//!
//! Nothing here panics on any input, and no `unsafe` is used.

use alloc::collections::{TryReserveError, VecDeque};
use alloc::string::String;
use alloc::vec::Vec;
use core::fmt;

use em_appkit::call::Status;
use em_appkit::value::{BadValue, Reader, Value};
use embedded_graphics_core::pixelcolor::Rgb565;

use crate::app::app_page::{HINT_HOLD, HINT_LEAVE, HINT_LEAVE_BALL};
use crate::app::touch::{TAP_MAX_MS, TAP_SLOP_PX};
use crate::canvas::Canvas;
use crate::geom::Rect;
use crate::input::{InputEvent, Key, TouchPhase};
use crate::paint::Paint;
use crate::text::{self, Face};
use crate::theme::{self, BG, CONTENT, FOCUS, HEADER, HEADER_HIT_GROW, HINT, SURFACE, TEXT, TEXT2};
use crate::widgets::{self, rect};

#[cfg(test)]
mod tests;

/// The most items on a page.
pub const PAGE_ITEMS_MAX: usize = 30;
/// The longest label, in characters.
pub const LABEL_MAX: usize = 200;
/// The longest a field may be made to hold, in characters; also its default.
pub const FIELD_MAX: usize = 64;
/// The longest button text, in characters.
pub const BUTTON_TEXT_MAX: usize = 40;
/// The most rows of a list.
pub const LIST_ROWS_MAX: usize = 100;
/// The longest text of a row of a list, in characters.
pub const ROW_TEXT_MAX: usize = 40;
/// The most rows in all lists of a page together.
pub const PAGE_ROWS_MAX: usize = 200;
/// The longest `id`, in bytes.
pub const ID_MAX: usize = 32;
/// The longest text of a dialog, in characters.
pub const DIALOG_TEXT_MAX: usize = 200;
/// The most buttons of a dialog.
pub const DIALOG_BUTTONS_MAX: usize = 3;
/// The longest name of a dialog's button, in characters.
pub const DIALOG_BUTTON_MAX: usize = 16;
/// The most characters of the app's name that are shown (the card's limit).
pub const NAME_MAX: usize = 24;
/// For how long after it appears a dialog ignores Enter and touch, in ms.
pub const DIALOG_GUARD_MS: u32 = 400;
/// The most events that wait for the app. One more is dropped (the app is busy), except that a
/// dialog is not closed then, so that its answer is never lost.
pub const EVENTS_MAX: usize = 8;

/// The item number of the page's `back` function in an event.
pub const ITEM_BACK: u8 = 254;
/// The item number of a dialog in an event.
pub const ITEM_DIALOG: u8 = 255;

/// Where the page's items are (px).
const PAD: i32 = 4;
/// Between two items.
const GAP: i32 = 4;
/// Left of text in a label.
const TEXT_X: i32 = 8;
/// Width a label wraps at.
const TEXT_W: u32 = 300;
/// Left and width of a field or a button.
const BOX_X: i32 = 4;
const BOX_W: i32 = 308;
/// Rows of a list and the page's rows cover this much, left of the scrollbar.
const ROW_W: i32 = 316;
/// The scrollbar.
const BAR_X: i32 = 316;
const BAR_W: i32 = 3;
/// Height of a field, a button and a row of a list; all at least the 28 px of a touch target.
const FIELD_H: i32 = 30;
const BUTTON_H: i32 = 30;
const ROW_H: i32 = 30;
/// What a press of Up or Down scrolls at most, when the next item is not in view.
const SCROLL_STEP: i32 = 60;
/// The height of the part of the screen the page has.
const VIEW_H: i32 = CONTENT.h as i32;

/// The panel of a dialog: left, width, inner margin, and the heights of its parts.
const DLG_X: i32 = 12;
const DLG_W: i32 = 296;
const DLG_INSET: i32 = 12;
const DLG_TOP: i32 = 8;
const DLG_TITLE_H: i32 = 22;
const DLG_BTN_H: i32 = 28;
const DLG_BTN_GAP: i32 = 4;
const DLG_BELOW: i32 = 8;

/// The hint line while a field has the focus: the one place the warning is repeated.
const HINT_TYPING: &str = "Typing goes to the app. Never type a PIN.";

/// The `Leave` box of the bar, left of the `App` tag.
const LEAVE_BOX: Rect = Rect::new(206, HEADER.y + 1, 64, HEADER.h - 4);
/// Where a touch means it: the box grown to the edges of the bar and up into the status bar.
const LEAVE_HIT: Rect = Rect::new(
    LEAVE_BOX.x - 4,
    HEADER.y - HEADER_HIT_GROW,
    LEAVE_BOX.w + 8,
    HEADER.h + HEADER_HIT_GROW,
);

/// The accent of everything an app draws, as the Apps section has it.
const ACCENT: Rgb565 = theme::APPS;

/// Why a request was refused. The status of the reply to the app is [`Refused::status`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refused {
    /// Something is missing, of another type, or not one of the allowed words.
    BadArgument,
    /// Something is longer or more than allowed.
    TooBig,
    /// There is no memory for it now.
    NoMemory,
}

impl Refused {
    /// The status of the reply.
    pub const fn status(self) -> Status {
        match self {
            Refused::BadArgument => Status::BadArgument,
            Refused::TooBig => Status::TooBig,
            Refused::NoMemory => Status::Full,
        }
    }
}

impl From<TryReserveError> for Refused {
    fn from(_: TryReserveError) -> Self {
        Refused::NoMemory
    }
}

impl From<BadValue> for Refused {
    fn from(_: BadValue) -> Self {
        Refused::BadArgument
    }
}

/// What the user did, for the app. The same three numbers as `em_lua::host::Event::Ui`, which the
/// firmware builds from it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UiEvent {
    /// The number of the page or dialog the request gave.
    pub page: u8,
    /// The item from 1, [`ITEM_BACK`] or [`ITEM_DIALOG`].
    pub item: u8,
    /// The row of a list or the button of a dialog, from 1; else 0.
    pub arg: u16,
}

/// What the firmware does after [`AppUi::input`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Nothing besides painting (see [`AppUi::take_redraw`]) and the events ([`AppUi::take_event`]).
    Used,
    /// The user asked to end the app, quietly.
    Close,
    /// The user leaves the app, which goes on. Only after [`AppUi::set_leaves`].
    Leave,
}

// ---- the page ---------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Style {
    Normal,
    Small,
    Bold,
}

impl Style {
    fn face(self) -> Face {
        match self {
            Style::Normal => Face::Body,
            Style::Small => Face::Small,
            Style::Bold => Face::BodyBold,
        }
    }

    fn color(self) -> Rgb565 {
        match self {
            Style::Small => TEXT2,
            _ => TEXT,
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
enum Body {
    Label {
        text: String,
        style: Style,
    },
    Field {
        text: String,
        max: usize,
        /// `on_enter` was given.
        enter: bool,
        /// The request gave a `text`: it replaces what the user typed under the same `id`.
        given: bool,
    },
    Button {
        text: String,
        click: bool,
    },
    List {
        rows: Vec<String>,
        pick: bool,
    },
}

#[derive(Clone, PartialEq, Eq)]
struct Item {
    id: Option<heapless::Vec<u8, ID_MAX>>,
    body: Body,
    /// Distance from the top of the page, px.
    top: i32,
    h: i32,
}

/// What can have the focus: an item, and for a list one of its rows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Unit {
    item: usize,
    row: usize,
}

/// The height of a line of `face` on a page.
fn line_h(face: Face) -> i32 {
    i32::from(face.font().line_height()) + 2
}

/// How many lines `s` takes at `width`, at least one.
fn line_count(face: Face, s: &str, width: u32) -> i32 {
    let mut n = 0i32;
    text::wrap(&face.font(), s, width, &mut |_| n = n.saturating_add(1));
    n.max(1)
}

impl Body {
    fn height(&self) -> i32 {
        match self {
            Body::Label { text, style } => {
                let face = style.face();
                line_count(face, text, TEXT_W) * line_h(face) + 4
            }
            Body::Field { .. } => FIELD_H,
            Body::Button { .. } => BUTTON_H,
            Body::List { rows, .. } => rows.len() as i32 * ROW_H,
        }
    }

    /// How many units of focus it has.
    fn units(&self) -> usize {
        match self {
            Body::Label { .. } => 0,
            Body::Field { .. } | Body::Button { .. } => 1,
            Body::List { rows, .. } => rows.len(),
        }
    }
}

/// The page of widgets. It has no `Debug`, nor has anything in it: it holds what the user typed.
#[derive(Clone, PartialEq, Eq)]
struct Page {
    number: u8,
    back: bool,
    items: Vec<Item>,
    /// Height of the whole column, px.
    total: i32,
    /// How far the column is scrolled up, px.
    scroll: i32,
    focus: Option<Unit>,
}

impl Page {
    fn max_scroll(&self) -> i32 {
        (self.total - VIEW_H).max(0)
    }

    fn set_scroll(&mut self, to: i32) -> bool {
        let to = to.clamp(0, self.max_scroll());
        let changed = to != self.scroll;
        self.scroll = to;
        changed
    }

    /// Top and height of a unit, from the top of the column.
    fn span(&self, u: Unit) -> Option<(i32, i32)> {
        let it = self.items.get(u.item)?;
        Some(match &it.body {
            Body::List { .. } => (it.top + u.row as i32 * ROW_H, ROW_H),
            _ => (it.top, it.h),
        })
    }

    fn visible(&self, u: Unit) -> bool {
        self.span(u)
            .is_some_and(|(y, h)| y >= self.scroll && y + h <= self.scroll + VIEW_H)
    }

    /// Scrolls just far enough to see the unit.
    fn reveal(&mut self, u: Unit) -> bool {
        match self.span(u) {
            Some((y, _)) if y < self.scroll => self.set_scroll(y),
            Some((y, h)) if y + h > self.scroll + VIEW_H => self.set_scroll(y + h - VIEW_H),
            _ => false,
        }
    }

    /// The first (`down`) or last unit of item `i`.
    fn edge_unit(&self, i: usize, down: bool) -> Option<Unit> {
        let n = self.items.get(i)?.body.units();
        let row = if down { 0 } else { n.checked_sub(1)? };
        (n > 0).then_some(Unit { item: i, row })
    }

    fn first_unit(&self) -> Option<Unit> {
        (0..self.items.len()).find_map(|i| self.edge_unit(i, true))
    }

    /// The unit after (`down`) or before `from`.
    fn neighbour(&self, from: Option<Unit>, down: bool) -> Option<Unit> {
        let Some(from) = from else {
            return if down { self.first_unit() } else { None };
        };
        if down {
            let rows = self.items.get(from.item)?.body.units();
            if from.row + 1 < rows {
                return Some(Unit {
                    row: from.row + 1,
                    ..from
                });
            }
            (from.item + 1..self.items.len()).find_map(|i| self.edge_unit(i, true))
        } else {
            if from.row > 0 {
                return Some(Unit {
                    row: from.row - 1,
                    ..from
                });
            }
            (0..from.item).rev().find_map(|i| self.edge_unit(i, false))
        }
    }

    /// One press of Up or Down. Whether anything changed.
    fn step(&mut self, down: bool) -> bool {
        let sign = if down { 1 } else { -1 };
        match self.neighbour(self.focus, down) {
            Some(n) if self.visible(n) => {
                self.focus = Some(n);
                true
            }
            Some(n) => {
                let Some((y, h)) = self.span(n) else {
                    return false;
                };
                // The scroll at which the unit is just in view.
                let goal = if down { y + h - VIEW_H } else { y };
                let by = (goal - self.scroll).abs().min(SCROLL_STEP);
                let moved = self.set_scroll(self.scroll + sign * by);
                if self.visible(n) {
                    self.focus = Some(n);
                    return true;
                }
                moved
            }
            None => self.set_scroll(self.scroll + sign * SCROLL_STEP),
        }
    }

    /// The unit under a point of the screen.
    fn hit(&self, x: u16, y: u16) -> Option<Unit> {
        let (x, y) = (i32::from(x), i32::from(y));
        if !CONTENT.contains(x, y) || x >= BAR_X {
            return None;
        }
        let at = y - i32::from(CONTENT.y) + self.scroll;
        let (i, it) = self
            .items
            .iter()
            .enumerate()
            .find(|(_, it)| at >= it.top && at < it.top + it.h)?;
        match &it.body {
            Body::Label { .. } => None,
            Body::Field { .. } | Body::Button { .. } => (BOX_X..BOX_X + BOX_W)
                .contains(&x)
                .then_some(Unit { item: i, row: 0 }),
            Body::List { .. } => Some(Unit {
                item: i,
                row: usize::try_from((at - it.top) / ROW_H).ok()?,
            }),
        }
    }

    /// The event that acting on a unit sends, if the app has a function for it.
    fn event_of(&self, u: Unit) -> Option<UiEvent> {
        let it = self.items.get(u.item)?;
        let arg = match &it.body {
            Body::Field { enter: true, .. } | Body::Button { click: true, .. } => 0,
            Body::List { pick: true, .. } => u16::try_from(u.row + 1).ok()?,
            _ => return None,
        };
        Some(UiEvent {
            page: self.number,
            item: u8::try_from(u.item + 1).ok()?,
            arg,
        })
    }

    fn focused_field(&mut self) -> Option<(&mut String, usize)> {
        let u = self.focus?;
        match &mut self.items.get_mut(u.item)?.body {
            Body::Field { text, max, .. } => Some((text, *max)),
            _ => None,
        }
    }

    fn field_has_focus(&self) -> bool {
        self.focus
            .and_then(|u| self.items.get(u.item))
            .is_some_and(|it| matches!(it.body, Body::Field { .. }))
    }

    /// The focus of a page that replaces this one: on the item with the same id, else the first
    /// unit that is in view at the top.
    fn carry_over_from(&mut self, old: &Page) -> Result<(), Refused> {
        // Typed text stays in a field that the app did not give a text.
        for it in &mut self.items {
            let Body::Field {
                text,
                max,
                given: false,
                ..
            } = &mut it.body
            else {
                continue;
            };
            let typed = old.items.iter().find_map(|o| match &o.body {
                Body::Field { text, .. } if o.id.is_some() && o.id == it.id => Some(text),
                _ => None,
            });
            if let Some(typed) = typed {
                let end = typed.char_indices().nth(*max).map_or(typed.len(), |c| c.0);
                text.clear();
                text.try_reserve(end)?;
                text.push_str(&typed[..end]);
            }
        }
        let kept = old.focus.and_then(|u| {
            let id = old.items.get(u.item)?.id.as_deref()?;
            let (i, new) = self
                .items
                .iter()
                .enumerate()
                .find(|(_, it)| it.id.as_deref() == Some(id))?;
            let n = new.body.units();
            // A list keeps its row if it can.
            (n > 0).then(|| Unit {
                item: i,
                row: u.row.min(n - 1),
            })
        });
        match kept {
            Some(u) => {
                self.focus = Some(u);
                self.set_scroll(old.scroll);
                self.reveal(u);
            }
            None => {
                self.focus = self.first_unit().filter(|u| self.visible(*u));
            }
        }
        Ok(())
    }
}

// ---- decoding ----------------------------------------------------------------------------------

/// `bytes` as text of at most `max` characters, made plain; `keep` are the control characters
/// that stay.
fn bounded(bytes: &[u8], keep: &str, max: usize) -> Result<String, Refused> {
    // A character takes at most 4 bytes, so more bytes than that hold more characters than `max`:
    // refused without reading them.
    if bytes.len() > max.saturating_mul(4) {
        return Err(Refused::TooBig);
    }
    let mut out = String::new();
    out.try_reserve(bytes.len())?;
    for (n, c) in text::plain_chars(bytes, keep).enumerate() {
        if n >= max {
            return Err(Refused::TooBig);
        }
        // What is replaced becomes one byte, so this fits already.
        out.push(c);
    }
    Ok(out)
}

/// Sets `slot`; a second time is refused (the same key twice).
fn once<T>(slot: &mut Option<T>, v: T) -> Result<(), Refused> {
    if slot.replace(v).is_some() {
        return Err(Refused::BadArgument);
    }
    Ok(())
}

fn string<'a>(r: &mut Reader<'a>) -> Result<Option<&'a [u8]>, Refused> {
    match r.value()? {
        Value::Str(s) => Ok(Some(s)),
        Value::Nil => Ok(None),
        _ => Err(Refused::BadArgument),
    }
}

fn flag(r: &mut Reader<'_>) -> Result<bool, Refused> {
    match r.value()? {
        Value::Bool(b) => Ok(b),
        _ => Err(Refused::BadArgument),
    }
}

/// An array of strings of at most `rows` entries, each of at most `each` characters.
fn strings(r: &mut Reader<'_>, rows: usize, each: usize) -> Result<Vec<String>, Refused> {
    let Value::Array(n) = r.value()? else {
        return Err(Refused::BadArgument);
    };
    if usize::from(n) > rows {
        return Err(Refused::TooBig);
    }
    let mut v = Vec::new();
    v.try_reserve_exact(usize::from(n))?;
    for _ in 0..n {
        let Value::Str(s) = r.value()? else {
            return Err(Refused::BadArgument);
        };
        v.push(bounded(s, "", each)?);
    }
    Ok(v)
}

/// What an item's map held, before it is checked against its kind.
#[derive(Default)]
struct Raw<'a> {
    kind: Option<&'a [u8]>,
    id: Option<&'a [u8]>,
    text: Option<&'a [u8]>,
    style: Option<&'a [u8]>,
    max: Option<i64>,
    rows: Option<Vec<String>>,
    on_enter: Option<bool>,
    on_click: Option<bool>,
    on_pick: Option<bool>,
}

/// `rows_left`: the rows that lists may still have on this page.
fn read_item(r: &mut Reader<'_>, rows_left: &mut usize) -> Result<Item, Refused> {
    let Value::Map(n) = r.value()? else {
        return Err(Refused::BadArgument);
    };
    let mut raw = Raw::default();
    for _ in 0..n {
        let key = r.key()?;
        match key {
            b"kind" => once(&mut raw.kind, string(r)?.ok_or(Refused::BadArgument)?)?,
            b"id" => {
                if let Some(s) = string(r)? {
                    once(&mut raw.id, s)?;
                }
            }
            b"text" => {
                if let Some(s) = string(r)? {
                    once(&mut raw.text, s)?;
                }
            }
            b"style" => {
                if let Some(s) = string(r)? {
                    once(&mut raw.style, s)?;
                }
            }
            b"max" => match r.value()? {
                Value::Int(i) => once(&mut raw.max, i)?,
                Value::Nil => {}
                _ => return Err(Refused::BadArgument),
            },
            b"items" => {
                let rows = strings(r, LIST_ROWS_MAX.min(*rows_left), ROW_TEXT_MAX)?;
                *rows_left -= rows.len();
                once(&mut raw.rows, rows)?;
            }
            b"on_enter" => once(&mut raw.on_enter, flag(r)?)?,
            b"on_click" => once(&mut raw.on_click, flag(r)?)?,
            b"on_pick" => once(&mut raw.on_pick, flag(r)?)?,
            _ => r.skip()?,
        }
    }
    let id = match raw.id {
        None => None,
        Some([]) => return Err(Refused::BadArgument),
        Some(id) => Some(heapless::Vec::from_slice(id).map_err(|_| Refused::BadArgument)?),
    };
    let text = raw.text.unwrap_or_default();
    let body = match raw.kind.ok_or(Refused::BadArgument)? {
        b"label" => Body::Label {
            text: bounded(text, "\n", LABEL_MAX)?,
            style: match raw.style {
                None | Some(b"normal") => Style::Normal,
                Some(b"small") => Style::Small,
                Some(b"bold") => Style::Bold,
                Some(_) => return Err(Refused::BadArgument),
            },
        },
        b"field" => {
            let max = match raw.max {
                None => FIELD_MAX,
                Some(m) if m < 1 => return Err(Refused::BadArgument),
                Some(m) => usize::try_from(m)
                    .ok()
                    .filter(|m| *m <= FIELD_MAX)
                    .ok_or(Refused::TooBig)?,
            };
            Body::Field {
                text: bounded(text, "", max)?,
                max,
                enter: raw.on_enter == Some(true),
                given: raw.text.is_some(),
            }
        }
        b"button" => Body::Button {
            text: bounded(text, "", BUTTON_TEXT_MAX)?,
            click: raw.on_click == Some(true),
        },
        b"list" => Body::List {
            rows: raw.rows.unwrap_or_default(),
            pick: raw.on_pick == Some(true),
        },
        _ => return Err(Refused::BadArgument),
    };
    Ok(Item {
        id,
        body,
        top: 0,
        h: 0,
    })
}

/// The number of a page or dialog.
fn number(r: &mut Reader<'_>) -> Result<u8, Refused> {
    match r.value()? {
        Value::Int(i) => u8::try_from(i)
            .ok()
            .filter(|n| *n != 0)
            .ok_or(Refused::BadArgument),
        _ => Err(Refused::BadArgument),
    }
}

fn start_of_call(r: &mut Reader<'_>, elements: u16) -> Result<(), Refused> {
    match r.value()? {
        Value::Array(n) if n == elements => Ok(()),
        _ => Err(Refused::BadArgument),
    }
}

impl Page {
    fn decode(request: &[u8]) -> Result<Page, Refused> {
        let mut r = Reader::new(request);
        start_of_call(&mut r, 3)?;
        let number = number(&mut r)?;
        let back = match r.value()? {
            Value::Bool(b) => b,
            Value::Nil => false,
            _ => return Err(Refused::BadArgument),
        };
        let Value::Array(n) = r.value()? else {
            return Err(Refused::BadArgument);
        };
        if usize::from(n) > PAGE_ITEMS_MAX {
            return Err(Refused::TooBig);
        }
        let mut items: Vec<Item> = Vec::new();
        items.try_reserve_exact(usize::from(n))?;
        let mut rows_left = PAGE_ROWS_MAX;
        for _ in 0..n {
            let item = read_item(&mut r, &mut rows_left)?;
            if let Some(id) = &item.id
                && items.iter().any(|o| o.id.as_ref() == Some(id))
            {
                return Err(Refused::BadArgument);
            }
            items.push(item);
        }
        r.finish()?;
        let mut y = PAD;
        for it in &mut items {
            it.top = y;
            it.h = it.body.height();
            y += it.h + GAP;
        }
        Ok(Page {
            number,
            back,
            items,
            total: y - GAP + PAD,
            scroll: 0,
            focus: None,
        })
    }
}

// ---- the dialog --------------------------------------------------------------------------------

/// The dialog. No `Debug`, as for [`Page`].
#[derive(Clone, PartialEq, Eq)]
struct Dialog {
    number: u8,
    text: String,
    buttons: Vec<String>,
    sel: usize,
    /// When it appeared, ms.
    since: u32,
    /// Lines of the text that are drawn, and whether more were cut.
    lines: i32,
    clipped: bool,
    /// The buttons stand side by side.
    side_by_side: bool,
}

/// Height of a line of a dialog's text.
fn body_lh() -> i32 {
    line_h(Face::Body)
}

impl Dialog {
    fn decode(request: &[u8], now_ms: u32) -> Result<Dialog, Refused> {
        let mut r = Reader::new(request);
        start_of_call(&mut r, 3)?;
        let number = number(&mut r)?;
        let text = match r.value()? {
            Value::Str(s) => bounded(s, "\n", DIALOG_TEXT_MAX)?,
            Value::Nil => String::new(),
            _ => return Err(Refused::BadArgument),
        };
        let Value::Array(n) = r.value()? else {
            return Err(Refused::BadArgument);
        };
        match usize::from(n) {
            0 => return Err(Refused::BadArgument),
            n if n > DIALOG_BUTTONS_MAX => return Err(Refused::TooBig),
            _ => {}
        }
        let mut buttons = Vec::new();
        buttons.try_reserve_exact(usize::from(n))?;
        for _ in 0..n {
            let Value::Str(s) = r.value()? else {
                return Err(Refused::BadArgument);
            };
            let name = bounded(s, "", DIALOG_BUTTON_MAX)?;
            // A button must say what it does: one that looks empty is no button.
            if name.trim().is_empty() {
                return Err(Refused::BadArgument);
            }
            buttons.push(name);
        }
        r.finish()?;
        let mut d = Dialog {
            number,
            text,
            buttons,
            sel: 0,
            since: now_ms,
            lines: 0,
            clipped: false,
            side_by_side: false,
        };
        d.fit();
        Ok(d)
    }

    fn inner_w() -> i32 {
        DLG_W - 2 * DLG_INSET
    }

    /// Chooses the arrangement of the buttons and how much of the text there is room for.
    fn fit(&mut self) {
        // At least one: a dialog is made with a button.
        let n = (self.buttons.len() as i32).max(1);
        let face = Face::Body.font();
        let widest = self
            .buttons
            .iter()
            .map(|b| text::width(&face, b) as i32)
            .max()
            .unwrap_or(0);
        let each = (Self::inner_w() - DLG_BTN_GAP * (n - 1)) / n;
        self.side_by_side = widest + 16 <= each;
        let wanted = if self.text.is_empty() {
            0
        } else {
            line_count(Face::Body, &self.text, Self::inner_w() as u32)
        };
        let room = (VIEW_H - 4 - self.fixed_h()) / body_lh();
        self.lines = wanted.min(room.max(1));
        self.clipped = wanted > self.lines;
    }

    /// Height of everything but the text.
    fn fixed_h(&self) -> i32 {
        let n = self.buttons.len() as i32;
        let buttons = if self.side_by_side {
            DLG_BTN_H
        } else {
            n * DLG_BTN_H + (n - 1) * DLG_BTN_GAP
        };
        DLG_TOP + DLG_TITLE_H + buttons + 2 * DLG_BELOW
    }

    fn panel(&self) -> Rect {
        let h = self.fixed_h() + self.lines * body_lh();
        rect(DLG_X, i32::from(CONTENT.y) + (VIEW_H - h) / 2, DLG_W, h)
    }

    fn button_rect(&self, i: usize) -> Rect {
        let p = self.panel();
        let n = self.buttons.len() as i32;
        let i = i as i32;
        let x = i32::from(p.x) + DLG_INSET;
        let y0 = i32::from(p.y) + i32::from(p.h) - DLG_BELOW - DLG_BTN_H;
        if self.side_by_side {
            let w = (Self::inner_w() - DLG_BTN_GAP * (n - 1)) / n;
            rect(x + i * (w + DLG_BTN_GAP), y0, w, DLG_BTN_H)
        } else {
            let y = y0 - (n - 1 - i) * (DLG_BTN_H + DLG_BTN_GAP);
            rect(x, y, Self::inner_w(), DLG_BTN_H)
        }
    }

    fn hit(&self, x: u16, y: u16) -> Option<usize> {
        (0..self.buttons.len()).find(|i| self.button_rect(*i).contains(i32::from(x), i32::from(y)))
    }

    fn guarded(&self, now_ms: u32) -> bool {
        now_ms.wrapping_sub(self.since) < DIALOG_GUARD_MS
    }
}

// ---- the whole --------------------------------------------------------------------------------

/// What a finger is doing.
#[derive(Clone, Copy, Debug)]
struct Gesture {
    x: u16,
    y: u16,
    t0: u32,
    target: Target,
    /// A drag: the page follows the finger, and it is no tap.
    drag: bool,
    scroll0: i32,
    /// Moved too far, or too long: it can be no tap.
    spoiled: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Target {
    None,
    Unit(Unit),
    Button(usize),
    /// The `Leave` box of the bar.
    Leave,
}

/// The page and the dialog of one running app, with what the user does to them.
///
/// See the [module documentation](self) for the interface and the wire form.
#[derive(Clone)]
pub struct AppUi {
    /// The app's name as shown: plain, without quotes.
    name: String,
    fullscreen: bool,
    page: Option<Page>,
    dialog: Option<Dialog>,
    events: VecDeque<UiEvent>,
    gesture: Option<Gesture>,
    redraw: bool,
    /// The app goes on when the user leaves it.
    leaves: bool,
}

impl fmt::Debug for AppUi {
    /// Without what the app shows and what the user typed.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AppUi")
            .field("page", &self.page.is_some())
            .field("dialog", &self.dialog.is_some())
            .field("events", &self.events.len())
            .finish_non_exhaustive()
    }
}

/// An app's name as it is shown: plain, a quote inside it a `'`, at most [`NAME_MAX`] characters (a
/// longer one is cut to 23 and an ellipsis).
/// The firmware puts the quotes around it.
pub fn clean_name(name: &str) -> String {
    let mut out: String = text::plain_chars(name.as_bytes(), "")
        .map(|c| if c == '"' { '\'' } else { c })
        .collect();
    // One that is cut says so, so that it is not taken for another name.
    if out.chars().count() > NAME_MAX {
        out = out.chars().take(NAME_MAX - 1).collect();
        out.push('\u{2026}');
    }
    out
}

impl AppUi {
    /// For the app called `name` (as the card gave it; it is made plain and cut here).
    /// `fullscreen`: the app may draw pictures, so a dialog over one does not bring the bar.
    pub fn new(name: &str, fullscreen: bool) -> Self {
        Self {
            name: clean_name(name),
            fullscreen,
            page: None,
            dialog: None,
            events: VecDeque::new(),
            gesture: None,
            redraw: false,
            leaves: false,
        }
    }

    /// Says whether the app goes on when the user leaves it, which the owner must have allowed. Then there
    /// is a `Leave` box in the bar, and Bksp leaves the app where it would close it.
    pub fn set_leaves(&mut self, leaves: bool) {
        self.redraw |= self.leaves != leaves;
        self.leaves = leaves;
    }

    /// The user has left the app: what they did last is not acted on any more, wherever it is. Only the
    /// answer to a dialog stays, for which the app waits.
    pub fn left(&mut self) {
        self.gesture = None;
        self.events.retain(|e| e.item == ITEM_DIALOG);
    }

    /// The user is back, and sees all of it anew. A dialog that came meanwhile ignores Enter and touch for
    /// [`DIALOG_GUARD_MS`] from now on.
    pub fn returned(&mut self, now_ms: u32) {
        self.gesture = None;
        if let Some(d) = &mut self.dialog {
            d.since = now_ms;
        }
        self.redraw = true;
    }

    /// The name the bar shows, without quotes.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// `ui.page`: shows the page the request describes, in place of the page and the dialog there
    /// were. When the request is refused nothing changes.
    ///
    /// # Errors
    ///
    /// [`Refused`], by the rules in the module documentation.
    pub fn set_page(&mut self, request: &[u8]) -> Result<(), Refused> {
        let mut page = Page::decode(request)?;
        match &self.page {
            Some(old) => page.carry_over_from(old)?,
            None => page.focus = page.first_unit().filter(|u| page.visible(*u)),
        }
        self.page = Some(page);
        self.dialog = None;
        self.events.clear();
        self.gesture = None;
        self.redraw = true;
        Ok(())
    }

    /// `ui.dialog`: shows a dialog over what is there, in place of a dialog that was there. `now_ms`
    /// is the clock that [`AppUi::input`] gets.
    ///
    /// # Errors
    ///
    /// [`Refused`], by the rules in the module documentation. When the request is refused nothing
    /// changes.
    pub fn set_dialog(&mut self, request: &[u8], now_ms: u32) -> Result<(), Refused> {
        let d = Dialog::decode(request, now_ms)?;
        // An answer to the dialog that is gone is for nobody.
        self.events.retain(|e| e.item != ITEM_DIALOG);
        self.dialog = Some(d);
        self.gesture = None;
        self.redraw = true;
        Ok(())
    }

    /// `ui.value`: what the field with this `id` holds now. `None`: there is no page or no such
    /// field. The text is plain and at most the field's `max` characters.
    pub fn value(&self, id: &[u8]) -> Option<&str> {
        self.page
            .as_ref()?
            .items
            .iter()
            .find_map(|it| match &it.body {
                Body::Field { text, .. } if it.id.as_deref() == Some(id) => Some(text.as_str()),
                _ => None,
            })
    }

    /// The app showed a picture: the page and the dialog are gone, and so is what was not taken.
    pub fn clear(&mut self) {
        self.page = None;
        self.dialog = None;
        self.events.clear();
        self.gesture = None;
        self.redraw = true;
    }

    /// The finger on the screen is somebody else's from now on: it does nothing here any more. For when
    /// something of the device lies over the app.
    pub fn let_go(&mut self) {
        self.gesture = None;
    }

    /// Whether there is a page.
    pub fn has_page(&self) -> bool {
        self.page.is_some()
    }

    /// Whether there is a dialog.
    pub fn has_dialog(&self) -> bool {
        self.dialog.is_some()
    }

    /// Whether the widgets have the input: when there is a page or a dialog. The app's own
    /// `input.on` handlers get nothing then.
    pub fn grabs_input(&self) -> bool {
        self.page.is_some() || self.dialog.is_some()
    }

    /// The next thing the user did for the app, oldest first.
    pub fn take_event(&mut self) -> Option<UiEvent> {
        self.events.pop_front()
    }

    /// Whether something that is shown changed since the last time this said so.
    pub fn take_redraw(&mut self) -> bool {
        core::mem::take(&mut self.redraw)
    }

    fn push(&mut self, e: UiEvent) -> bool {
        if self.events.len() >= EVENTS_MAX || self.events.try_reserve(1).is_err() {
            return false;
        }
        self.events.push_back(e);
        true
    }

    /// One input event. `now_ms` is a clock that wraps at 2^32.
    pub fn input(&mut self, ev: InputEvent, now_ms: u32) -> Outcome {
        if !self.grabs_input() {
            return Outcome::Used;
        }
        match ev {
            InputEvent::Touch { x, y, phase } => self.touch(x, y, phase, now_ms),
            _ => {
                // Any other input ends a touch.
                self.gesture = None;
                match ev {
                    InputEvent::Key(k) => self.key(k, now_ms),
                    InputEvent::Click => self.key(Key::Enter, now_ms),
                    InputEvent::Ball { dx, dy } => {
                        self.ball(dx, dy);
                        Outcome::Used
                    }
                    InputEvent::Touch { .. } => Outcome::Used,
                }
            }
        }
    }

    fn ball(&mut self, dx: i8, dy: i8) {
        let sign = |v: i8| i32::from(v.signum());
        if let Some(d) = &mut self.dialog {
            // A dialog moves along both axes.
            let by = if dy != 0 { sign(dy) } else { sign(dx) };
            let to = d.sel.saturating_add_signed(by as isize);
            let to = to.min(d.buttons.len().saturating_sub(1));
            if to != d.sel {
                d.sel = to;
                self.redraw = true;
            }
        } else if dy != 0
            && let Some(p) = &mut self.page
            && p.step(dy > 0)
        {
            self.redraw = true;
        }
    }

    fn key(&mut self, k: Key, now_ms: u32) -> Outcome {
        if self.dialog.is_some() {
            if k == Key::Enter {
                self.pick(now_ms);
            }
            return Outcome::Used;
        }
        let Some(p) = &mut self.page else {
            return Outcome::Used;
        };
        match k {
            Key::Enter => {
                if let Some(e) = p.focus.and_then(|u| p.event_of(u)) {
                    self.push(e);
                }
            }
            Key::Char(b) if (0x20..=0x7E).contains(&b) => {
                let focus = p.focus;
                if let Some((text, max)) = p.focused_field()
                    && text.chars().count() < max
                    && text.try_reserve(1).is_ok()
                {
                    text.push(char::from(b));
                    if let Some(u) = focus {
                        p.reveal(u);
                    }
                    self.redraw = true;
                }
            }
            Key::Backspace => {
                let focus = p.focus;
                if let Some((text, _)) = p.focused_field() {
                    if text.pop().is_some() {
                        if let Some(u) = focus {
                            p.reveal(u);
                        }
                        self.redraw = true;
                    }
                } else if p.back {
                    let e = UiEvent {
                        page: p.number,
                        item: ITEM_BACK,
                        arg: 0,
                    };
                    self.push(e);
                } else if self.leaves {
                    return Outcome::Leave;
                } else {
                    return Outcome::Close;
                }
            }
            _ => {}
        }
        Outcome::Used
    }

    /// Enter on the dialog: the user picks the button with the focus.
    fn pick(&mut self, now_ms: u32) {
        let Some(d) = &self.dialog else { return };
        if d.guarded(now_ms) {
            return;
        }
        let e = UiEvent {
            page: d.number,
            item: ITEM_DIALOG,
            arg: u16::try_from(d.sel + 1).unwrap_or(u16::MAX),
        };
        // With no room for the answer the dialog stays, to be picked again.
        if self.push(e) {
            self.dialog = None;
            self.redraw = true;
        }
    }

    fn touch(&mut self, x: u16, y: u16, phase: TouchPhase, now_ms: u32) -> Outcome {
        match phase {
            TouchPhase::Down => self.touch_down(x, y, now_ms),
            TouchPhase::Move => self.touch_move(x, y, now_ms),
            TouchPhase::Up => return self.touch_up(x, y, now_ms),
        }
        Outcome::Used
    }

    /// Whether the bar is there, with the page, or with a dialog of an app that has no picture.
    fn has_bar(&self) -> bool {
        self.page.is_some() || (self.dialog.is_some() && !self.fullscreen)
    }

    fn leave_hit(&self, x: u16, y: u16) -> bool {
        self.leaves && self.has_bar() && LEAVE_HIT.contains(x.into(), y.into())
    }

    fn touch_down(&mut self, x: u16, y: u16, now_ms: u32) {
        let (target, scroll0) = if self.leave_hit(x, y) {
            (Target::Leave, 0)
        } else if let Some(d) = &mut self.dialog {
            let t = d.hit(x, y).map_or(Target::None, Target::Button);
            if let Target::Button(i) = t
                && d.sel != i
            {
                d.sel = i;
                self.redraw = true;
            }
            (t, 0)
        } else if let Some(p) = &mut self.page {
            let t = p.hit(x, y).map_or(Target::None, Target::Unit);
            if let Target::Unit(u) = t
                && p.focus != Some(u)
            {
                p.focus = Some(u);
                self.redraw = true;
            }
            (t, p.scroll)
        } else {
            return;
        };
        self.gesture = Some(Gesture {
            x,
            y,
            t0: now_ms,
            target,
            drag: false,
            scroll0,
            spoiled: false,
        });
    }

    fn touch_move(&mut self, x: u16, y: u16, now_ms: u32) {
        let Some(g) = &mut self.gesture else { return };
        let (dx, dy) = (i32::from(x) - i32::from(g.x), i32::from(y) - i32::from(g.y));
        if dx * dx + dy * dy > TAP_SLOP_PX * TAP_SLOP_PX {
            g.spoiled = true;
        }
        if now_ms.wrapping_sub(g.t0) > TAP_MAX_MS {
            g.spoiled = true;
        }
        // A vertical move of the page that is taller than the screen is a drag.
        if g.spoiled
            && g.target != Target::Leave
            && dy.abs() > dx.abs()
            && self.dialog.is_none()
            && let Some(p) = &mut self.page
        {
            g.drag = true;
            if p.set_scroll(g.scroll0 - dy) {
                self.redraw = true;
            }
        }
    }

    fn touch_up(&mut self, x: u16, y: u16, now_ms: u32) -> Outcome {
        let Some(g) = self.gesture.take() else {
            return Outcome::Used;
        };
        let tap = !g.spoiled && !g.drag && now_ms.wrapping_sub(g.t0) <= TAP_MAX_MS;
        if !tap {
            return Outcome::Used;
        }
        if g.target == Target::Leave {
            if self.leave_hit(x, y) {
                return Outcome::Leave;
            }
        } else if let Some(d) = &self.dialog {
            // It ends where it began.
            if g.target != Target::None && d.hit(x, y).map(Target::Button) == Some(g.target) {
                self.pick(now_ms);
            }
        } else if let Some(p) = &mut self.page
            && let Target::Unit(u) = g.target
            && p.hit(x, y) == Some(u)
        {
            let e = p.event_of(u);
            if let Some(e) = e {
                self.push(e);
            }
        }
        Outcome::Used
    }
}

// ---- painting ----------------------------------------------------------------------------------

/// Draws `prefix`, a quote, `name` cut with an ellipsis to fit, and a quote, from `x`, so that the
/// whole is at most `max_w` wide. The name cannot push the closing quote out.
// A drawing helper: canvas, face, place, text and colour.
#[allow(clippy::too_many_arguments)]
fn draw_quoted(
    c: &mut Canvas<'_>,
    face: Face,
    x: i32,
    base: i32,
    max_w: i32,
    prefix: &str,
    name: &str,
    color: Rgb565,
) {
    let f = face.font();
    let x1 = text::draw(c, &f, x, base, prefix, color);
    let x1 = text::draw(c, &f, x1, base, "\"", color);
    let close = text::width(&f, "\"") as i32;
    let room = (max_w - (x1 - x) - close).max(0) as u32;
    let x2 = text::draw_ellipsized(c, &f, x1, base, name, room, color);
    text::draw(c, &f, x2, base, "\"", color);
}

/// The `App` tag: a small filled pill ending at `right`, in the band `[y, y + h)`. Returns its
/// width. A text tag, so that it is not colour alone.
fn draw_tag(c: &mut Canvas<'_>, right: i32, y: i32, h: i32) -> i32 {
    let f = Face::Small.font();
    let w = text::width(&f, "App") as i32 + 10;
    let (th, x) = (16, right - w);
    let ty = y + (h - th) / 2;
    c.fill_rect(rect(x, ty, w, th), ACCENT);
    // Round the corners off.
    let behind = |c: &mut Canvas<'_>, cx, cy| c.fill_rect(rect(cx, cy, 1, 1), SURFACE);
    for (cx, cy) in [
        (x, ty),
        (x + w - 1, ty),
        (x, ty + th - 1),
        (x + w - 1, ty + th - 1),
    ] {
        behind(c, cx, cy);
    }
    let base = text::baseline_in(&f, ty, th);
    text::draw(c, &f, x + 5, base, "App", BG);
    w
}

/// Paints the bar: the app's quoted name in bold at the left and the `App` tag at the right, at the
/// place of a section header, with no back chevron. `name` is [`clean_name`]'s. `leaves`: with the
/// `Leave` box, and less room for the name.
fn paint_bar(p: &mut Paint<'_, '_>, name: &str, leaves: bool) {
    p.cell(
        HEADER,
        |h| {
            h.str("app-bar").str(name).bool(leaves);
        },
        |c| {
            c.fill_rect(HEADER, SURFACE);
            let (y, h) = (i32::from(HEADER.y), i32::from(HEADER.h) - 2);
            let tag = draw_tag(c, 312, y, h);
            let f = Face::BodyBold.font();
            let base = text::baseline_in(&f, y, h);
            let end = if leaves {
                widgets::outline(c, LEAVE_BOX, ACCENT);
                widgets::label_center(c, Face::Small, LEAVE_BOX, "Leave", TEXT);
                i32::from(LEAVE_BOX.x)
            } else {
                312 - tag
            };
            draw_quoted(c, Face::BodyBold, 8, base, end - 8 - 8, "", name, TEXT);
            c.fill_rect(rect(0, y + h, 320, 2), ACCENT);
        },
    );
}

fn paint_hint(p: &mut Paint<'_, '_>, s: &'static str) {
    p.cell(
        HINT,
        |h| {
            h.str("app-hint").str(s);
        },
        |c| {
            c.fill_rect(HINT, SURFACE);
            let (y, h) = (i32::from(HINT.y), i32::from(HINT.h));
            widgets::label(c, Face::Small, 8, y, h, 304, s, TEXT2);
        },
    );
}

/// The part of the body that a piece of the page covers, if any: `y` is its top on the screen and
/// may be above the body.
fn in_body(x: i32, y: i32, w: i32, h: i32) -> Option<Rect> {
    let (top, bottom) = (i32::from(CONTENT.y), CONTENT.bottom() as i32);
    let (y0, y1) = (y.max(top), (y + h).min(bottom));
    (y1 > y0).then(|| rect(x, y0, w, y1 - y0))
}

impl Page {
    fn paint(&self, p: &mut Paint<'_, '_>, show_focus: bool) {
        p.cell(
            CONTENT,
            |h| {
                h.str("app-body");
            },
            |c| c.fill_rect(CONTENT, BG),
        );
        let top = i32::from(CONTENT.y) - self.scroll;
        for (i, it) in self.items.iter().enumerate() {
            let y = top + it.top;
            if y >= CONTENT.bottom() as i32 || y + it.h <= i32::from(CONTENT.y) {
                continue;
            }
            let focus = self.focus.filter(|_| show_focus);
            match &it.body {
                Body::Label { text, style } => {
                    let Some(cell) = in_body(0, y, ROW_W, it.h) else {
                        continue;
                    };
                    p.cell(
                        cell,
                        |h| {
                            h.str(text).u8(*style as u8).i32(y);
                        },
                        |c| paint_label(c, y, text, *style),
                    );
                }
                Body::Field { text, .. } => {
                    let focused = focus.is_some_and(|u| u.item == i);
                    let Some(cell) = in_body(BOX_X, y, BOX_W, it.h) else {
                        continue;
                    };
                    p.cell(
                        cell,
                        |h| {
                            h.str(text).bool(focused).i32(y);
                        },
                        |c| paint_field(c, y, text, focused),
                    );
                }
                Body::Button { text, .. } => {
                    let focused = focus.is_some_and(|u| u.item == i);
                    let Some(cell) = in_body(BOX_X, y, BOX_W, it.h) else {
                        continue;
                    };
                    p.cell(
                        cell,
                        |h| {
                            h.str(text).bool(focused).i32(y);
                        },
                        |c| {
                            let r = rect(BOX_X, y, BOX_W, BUTTON_H);
                            widgets::button(c, r, text, focused, true, ACCENT);
                        },
                    );
                }
                Body::List { rows, .. } => {
                    // Only the rows in view.
                    let first = ((i32::from(CONTENT.y) - y) / ROW_H).max(0) as usize;
                    for (row, s) in rows.iter().enumerate().skip(first) {
                        let ry = y + row as i32 * ROW_H;
                        if ry >= CONTENT.bottom() as i32 {
                            break;
                        }
                        let focused = focus == Some(Unit { item: i, row });
                        let Some(cell) = in_body(0, ry, ROW_W, ROW_H) else {
                            continue;
                        };
                        p.cell(
                            cell,
                            |h| {
                                h.str(s).bool(focused).i32(ry);
                            },
                            |c| paint_row(c, ry, s, focused),
                        );
                    }
                }
            }
        }
        let bar = rect(BAR_X, i32::from(CONTENT.y), BAR_W, i32::from(CONTENT.h));
        let (total, scroll) = (self.total, self.scroll);
        p.cell(
            bar,
            |h| {
                h.str("app-scroll").i32(total).i32(scroll);
            },
            |c| {
                widgets::scrollbar(
                    c,
                    bar,
                    total.max(0) as usize,
                    scroll.max(0) as usize,
                    VIEW_H as usize,
                    ACCENT,
                );
            },
        );
    }
}

fn paint_label(c: &mut Canvas<'_>, y: i32, s: &str, style: Style) {
    let face = style.face();
    let f = face.font();
    let lh = line_h(face);
    let area = CONTENT;
    c.fill_rect(rect(0, y, ROW_W, 4 + lh * line_count(face, s, TEXT_W)), BG);
    let mut n = 0;
    text::wrap(&f, s, TEXT_W, &mut |range| {
        let ly = y + 2 + n * lh;
        n += 1;
        if ly + lh > i32::from(area.y) && ly < area.bottom() as i32 {
            let base = text::baseline_in(&f, ly, lh);
            text::draw(c, &f, TEXT_X, base, &s[range], style.color());
        }
    });
}

fn paint_field(c: &mut Canvas<'_>, y: i32, s: &str, focused: bool) {
    let r = rect(BOX_X, y, BOX_W, FIELD_H);
    c.fill_rect(r, SURFACE);
    widgets::outline(c, r, if focused { ACCENT } else { FOCUS });
    let f = Face::Body.font();
    let room = BOX_W - 16 - if focused { 3 } else { 0 };
    // The end of the text is where the typing is: the start is what is cut.
    let (start, cut) = tail_fit(&f, s, room as u32);
    let base = text::baseline_in(&f, y, FIELD_H);
    let mut x = BOX_X + 8;
    if cut {
        x = text::draw(c, &f, x, base, "\u{2026}", TEXT2);
    }
    let end = text::draw(c, &f, x, base, &s[start..], TEXT);
    if focused {
        c.fill_rect(rect(end + 1, y + 6, 1, FIELD_H - 12), ACCENT);
    }
}

/// Where the longest end of `s` that fits `max_w` px starts (leaving room for an ellipsis when it
/// is cut), and whether it was cut.
fn tail_fit(f: &crate::font::Font<'_>, s: &str, max_w: u32) -> (usize, bool) {
    if text::width(f, s) <= max_w {
        return (0, false);
    }
    let budget = (u64::from(max_w) * 16).saturating_sub(u64::from(f.advance_q4('\u{2026}')));
    let mut pen = 0u64;
    let mut start = s.len();
    for (i, ch) in s.char_indices().rev() {
        pen += u64::from(f.advance_q4(ch));
        if pen > budget {
            break;
        }
        start = i;
    }
    (start, true)
}

fn paint_row(c: &mut Canvas<'_>, y: i32, s: &str, focused: bool) {
    let r = rect(0, y, ROW_W, ROW_H);
    widgets::row_frame(c, r, focused, ACCENT);
    c.fill_rect(
        rect(0, y + ROW_H - 1, ROW_W, 1),
        if focused { FOCUS } else { SURFACE },
    );
    widgets::label(c, Face::Body, 12, y, ROW_H - 1, ROW_W - 12 - 24, s, TEXT);
    if focused {
        widgets::label(c, Face::BodyBold, ROW_W - 20, y, ROW_H - 1, 14, ">", ACCENT);
    }
}

impl Dialog {
    fn paint(&self, p: &mut Paint<'_, '_>, name: &str) {
        let r = self.panel();
        p.cell(
            r,
            |h| {
                h.str("app-dialog")
                    .str(name)
                    .str(&self.text)
                    .usize(self.sel);
                for b in &self.buttons {
                    h.str(b);
                }
            },
            |c| self.draw(c, r, name),
        );
    }

    fn draw(&self, c: &mut Canvas<'_>, r: Rect, name: &str) {
        c.fill_rect(r, SURFACE);
        widgets::outline(c, r, ACCENT);
        let (x, y) = (i32::from(r.x) + DLG_INSET, i32::from(r.y) + DLG_TOP);
        let tag = draw_tag(c, x + Self::inner_w(), y, DLG_TITLE_H);
        let f = Face::BodyBold.font();
        let base = text::baseline_in(&f, y, DLG_TITLE_H);
        draw_quoted(
            c,
            Face::BodyBold,
            x,
            base,
            Self::inner_w() - tag - 8,
            "From ",
            name,
            TEXT,
        );
        let f = Face::Body.font();
        let lh = body_lh();
        let top = y + DLG_TITLE_H;
        let mut n = 0;
        text::wrap(&f, &self.text, Self::inner_w() as u32, &mut |range| {
            n += 1;
            let ly = top + (n - 1) * lh;
            let base = text::baseline_in(&f, ly, lh);
            if n < self.lines || (n == self.lines && !self.clipped) {
                text::draw(c, &f, x, base, &self.text[range], TEXT);
            } else if n == self.lines {
                // The last line there is room for takes the rest, cut with an ellipsis.
                text::draw_ellipsized(
                    c,
                    &f,
                    x,
                    base,
                    &self.text[range.start..],
                    Self::inner_w() as u32,
                    TEXT,
                );
            }
        });
        for (i, b) in self.buttons.iter().enumerate() {
            widgets::button(c, self.button_rect(i), b, i == self.sel, true, ACCENT);
        }
    }
}

impl AppUi {
    /// Paints what the app has on the screen, in the two modes of [`Paint`]. See the module
    /// documentation for what that is.
    pub fn paint(&self, p: &mut Paint<'_, '_>) {
        let chrome = self.has_bar();
        if chrome {
            paint_bar(p, &self.name, self.leaves);
            match &self.page {
                Some(page) => page.paint(p, self.dialog.is_none()),
                None => p.cell(
                    CONTENT,
                    |h| {
                        h.str("app-body");
                    },
                    |c| c.fill_rect(CONTENT, BG),
                ),
            }
        }
        if let Some(d) = &self.dialog {
            d.paint(p, &self.name);
        }
        if chrome {
            let typing =
                self.dialog.is_none() && self.page.as_ref().is_some_and(Page::field_has_focus);
            // Bksp does nothing with a dialog open, and goes back on a page that has somewhere to go.
            let bksp = self.dialog.is_none() && self.page.as_ref().is_some_and(|page| !page.back);
            let hint = match (typing, self.leaves) {
                (true, _) => HINT_TYPING,
                (false, false) => HINT_HOLD,
                (false, true) if bksp => HINT_LEAVE,
                (false, true) => HINT_LEAVE_BALL,
            };
            paint_hint(p, hint);
        }
    }
}
