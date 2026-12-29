//! The pages where the owner decides whether an app from the card may open: what it is and what
//! it asks for, the question about what an earlier app with the same id saved, and the warnings
//! with the choice.
//!
//! This is the security boundary of card apps, so four things here are requirements, not taste:
//!
//! - **Words.** The permissions, the warnings and what an approval covers are the words of the
//!   design (`phase3-ux.md` with its amendments). A state is a word; colour only adds to it.
//! - **Nothing unseen.** While a line about a permission or a warning is below the edge, the right button
//!   says "More" and scrolls. The page after it, and Allow, come only when all have been in view. Where
//!   "More" turns into "Allow", Cancel is lit again and the waiting below starts anew.
//! - **Defaults.** Cancel is the lit button when a page opens, except on the question about saved
//!   data, where it is "Delete".
//! - **Timing.** On a page where one press decides (the question and the choice), input counts only
//!   after [`LIT_MS`] on the lit page and [`QUIET_MS`] without any input. Input that is ignored
//!   starts the quiet time anew, so a held or repeated key never gets through, and neither does a
//!   rhythm the user learned in an app. See [`Gate`].
//!
//! The page holds no approval logic. It shows what the node's [`AskInfo`] says, and says
//! [`AppCmd::Allow`] or [`AppCmd::Cancel`] when the user does.

use alloc::string::String;
use alloc::vec::Vec;

use embedded_graphics_core::pixelcolor::Rgb565;
use heapless::String as HString;

use crate::app::Ui;
use crate::app::app_page::quoted;
use crate::format::{self, fmt};
use crate::geom::Rect;
use crate::input::{InputEvent, Key};
use crate::model::{AskInfo, CardAppState, Perms};
use crate::paint::Paint;
use crate::screens::card_apps::{ALWAYS, Line, combo_lines, line_h, perm_words};
use crate::text::{self, Face};
use crate::theme::{self, BG, CONTACTS, CONTENT, DIM, TEXT, TEXT2};
use crate::widgets;

/// How long a page that decides must be lit before input counts, milliseconds.
pub const LIT_MS: u32 = 1_500;
/// How long there must be no input before input counts, milliseconds.
pub const QUIET_MS: u32 = 700;
/// Width of a button.
pub const BTN_W: u16 = 148;
/// Height of a button: also its touch target.
pub const BTN_H: u16 = 28;
/// Top of the buttons.
pub const BTN_Y: u16 = CONTENT.y + CONTENT.h - BTN_H - 2;
/// The text above the buttons.
pub const AREA: Rect = Rect::new(0, CONTENT.y, 320, BTN_Y - CONTENT.y - 2);

const X: i32 = 8;
const W: u32 = 296;

/// When input counts on a page where one press decides.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Gate {
    /// When the page was lit, or the screen lit again.
    lit: u32,
    /// The last input of any kind.
    last: u32,
}

impl Gate {
    /// A page that was lit at `now`.
    pub fn new(now: u32) -> Self {
        Self {
            lit: now,
            last: now,
        }
    }

    /// The screen was dark and is lit again at `now`: the page counts as new.
    pub fn relight(&mut self, now: u32) {
        *self = Self::new(now);
    }

    /// Whether input counts at `now`.
    pub fn ready(&self, now: u32) -> bool {
        now.wrapping_sub(self.lit) >= LIT_MS && now.wrapping_sub(self.last) >= QUIET_MS
    }

    /// Input arrived at `now`, counted or not: the quiet time starts anew.
    pub fn note(&mut self, now: u32) {
        self.last = now;
    }

    /// When input will count if none comes before.
    pub fn open_at(&self) -> u32 {
        let lit = self.lit.wrapping_add(LIT_MS);
        let quiet = self.last.wrapping_add(QUIET_MS);
        // The later of the two, on the wrapping clock.
        if quiet.wrapping_sub(lit) < u32::MAX / 2 {
            quiet
        } else {
            lit
        }
    }
}

/// A page of the approval.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AskPage {
    /// What the app is and what it asks for.
    Facts,
    /// What an earlier app with this id saved: delete or keep.
    Question,
    /// The warnings and the choice.
    Warn,
}

/// What the page asks the UI to do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Out {
    /// Nothing, or only the page itself changed.
    Stay,
    /// The user leaves: do not open the app.
    Cancel,
    /// The user allows the app.
    Allow {
        /// Delete what an earlier app with this id saved.
        delete_data: bool,
    },
}

/// The approval pages, as the user is in them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ask {
    /// What the node asks.
    pub info: AskInfo,
    /// The page.
    pub page: AskPage,
    /// The lit button: 0 is the left one.
    pub sel: usize,
    /// Scroll, in pixels.
    pub top: i32,
    /// The answer to the question about saved data.
    pub delete: bool,
    /// When input counts.
    pub gate: Gate,
    /// The node found saved data after Allow, and asks again.
    pub again: bool,
    /// The page, laid out.
    pub lines: Vec<Line>,
    /// Its height.
    pub height: i32,
    /// Where the lines end that must have been in view: about the permissions on the first page, the
    /// warnings on the last (0 on the question).
    must_end: i32,
}

impl Ask {
    /// The first page, lit at `now`.
    pub fn new(info: AskInfo, now: u32) -> Self {
        let mut a = Self {
            info,
            page: AskPage::Facts,
            sel: 0,
            top: 0,
            delete: true,
            gate: Gate::new(now),
            again: false,
            lines: Vec::new(),
            height: 0,
            must_end: 0,
        };
        a.layout();
        a
    }

    /// Whether the node asks about saved data of an earlier app: only for a new app.
    pub fn has_question(&self) -> bool {
        self.info.app.state == CardAppState::New && self.info.saved_data.is_some()
    }

    /// How many pages there are.
    pub fn pages(&self) -> usize {
        if self.has_question() { 3 } else { 2 }
    }

    /// The number of the page, from 1.
    pub fn number(&self) -> usize {
        match self.page {
            AskPage::Facts => 1,
            AskPage::Question => 2,
            AskPage::Warn => self.pages(),
        }
    }

    /// "1 of 2".
    pub fn counter(&self) -> HString<24> {
        fmt!(24, "{} of {}", self.number(), self.pages())
    }

    /// A page where one press decides, and so waits for the [`Gate`].
    pub fn gated(&self) -> bool {
        self.page != AskPage::Facts
    }

    /// The hint line.
    pub fn hint(&self) -> &'static str {
        match (self.page, self.scrolls()) {
            (AskPage::Facts, false) => "Left/Right choose   Enter act   Bksp cancel",
            (AskPage::Facts, true) => "Up/Down read   Left/Right choose   Bksp cancel",
            (_, false) => "Left/Right choose   Enter act   Bksp back",
            (_, true) => "Up/Down read   Left/Right choose   Bksp back",
        }
    }

    /// The labels of the two buttons.
    pub fn labels(&self) -> [&'static str; 2] {
        match self.page {
            AskPage::Facts if self.more() => ["Cancel", "More"],
            AskPage::Facts => ["Cancel", "Next"],
            AskPage::Question => ["Delete", "Keep"],
            AskPage::Warn if self.more() => ["Cancel", "More"],
            AskPage::Warn => ["Cancel", "Allow"],
        }
    }

    /// The area the page's own text is seen in.
    pub fn text_h(&self) -> i32 {
        i32::from(AREA.h)
    }

    /// Whether the text is taller than its area.
    pub fn scrolls(&self) -> bool {
        self.height > self.text_h()
    }

    /// Whether a line about a permission, or a warning, is still below the edge.
    pub fn more(&self) -> bool {
        self.must_end > self.top + self.text_h()
    }

    /// Scrolls down by a page. The last line seen stays in view, now at the top.
    fn page_down(&mut self) {
        let edge = self.top + self.text_h();
        let seen = self.lines.iter().filter(|l| l.y + l.h <= edge).map(|l| l.y);
        let top = seen.max().unwrap_or(edge).max(self.top + 1);
        self.top = top.min(self.max_top());
    }

    fn max_top(&self) -> i32 {
        (self.height - self.text_h()).max(0)
    }

    /// Scrolls by `px` pixels, at `now`.
    pub fn scroll(&mut self, px: i32, now: u32) {
        let more = self.more();
        self.top = (self.top + px).clamp(0, self.max_top());
        self.allow_appears(more, now);
    }

    /// When "Allow" has come in the place of "More", at `now`, lights Cancel, and the page counts as new:
    /// nobody allows an app with a press that was meant for reading on. `more` is what [`Ask::more`] said
    /// before. For everything that moves or changes the text.
    fn allow_appears(&mut self, more: bool, now: u32) {
        if self.page == AskPage::Warn && more && !self.more() {
            self.sel = 0;
            self.gate.relight(now);
        }
    }

    /// The node's word changed under the page (not what the user is asked): lays it out again.
    pub fn refresh(&mut self, info: AskInfo, now: u32) {
        let more = self.more();
        self.info = info;
        if self.page == AskPage::Question && !self.has_question() {
            self.page = AskPage::Facts;
        }
        self.layout();
        self.allow_appears(more, now);
    }

    fn go(&mut self, page: AskPage, now: u32) {
        self.page = page;
        self.top = 0;
        // Cancel is lit where the page opens, "Delete" where the question does.
        self.sel = 0;
        self.gate.relight(now);
        self.layout();
    }

    /// One key, trackball move or click that counts.
    pub fn input(&mut self, ev: InputEvent, now: u32) -> Out {
        let more = self.more();
        match ev {
            InputEvent::Ball { dx, dy } => {
                if dx != 0 {
                    self.sel = usize::from(dx > 0);
                } else if dy != 0 {
                    if self.scrolls() {
                        self.top = crate::screens::card_apps::snap(
                            &self.lines,
                            self.top,
                            i32::from(dy.signum()),
                            self.max_top(),
                        );
                        self.allow_appears(more, now);
                    } else {
                        self.sel = usize::from(dy > 0);
                    }
                }
                Out::Stay
            }
            InputEvent::Click | InputEvent::Key(Key::Enter) => self.press(self.sel, now),
            InputEvent::Key(Key::Backspace) => self.back(now),
            InputEvent::Key(Key::Other(crate::app::ESC)) => self.back(now),
            _ => Out::Stay,
        }
    }

    /// Back one page, or out of the approval from the first.
    pub fn back(&mut self, now: u32) -> Out {
        match self.page {
            AskPage::Facts => Out::Cancel,
            AskPage::Question => {
                self.go(AskPage::Facts, now);
                Out::Stay
            }
            AskPage::Warn => {
                let prev = if self.has_question() {
                    AskPage::Question
                } else {
                    AskPage::Facts
                };
                self.go(prev, now);
                Out::Stay
            }
        }
    }

    /// Button `i` is pressed.
    pub fn press(&mut self, i: usize, now: u32) -> Out {
        match (self.page, i) {
            (AskPage::Facts, 0) => Out::Cancel,
            (AskPage::Facts | AskPage::Warn, 1..) if self.more() => {
                self.page_down();
                self.allow_appears(true, now);
                Out::Stay
            }
            (AskPage::Facts, _) => {
                let next = if self.has_question() {
                    AskPage::Question
                } else {
                    AskPage::Warn
                };
                self.go(next, now);
                Out::Stay
            }
            (AskPage::Question, i) => {
                self.delete = i == 0;
                self.go(AskPage::Warn, now);
                Out::Stay
            }
            (AskPage::Warn, 0) => Out::Cancel,
            (AskPage::Warn, _) => Out::Allow {
                delete_data: self.delete && self.has_question(),
            },
        }
    }

    /// The button under a touch.
    pub fn hit(x: u16, y: u16) -> Option<usize> {
        (0..2).find(|&i| button_rect(i).contains(i32::from(x), i32::from(y)))
    }

    /// Lays the page out again.
    pub fn layout(&mut self) {
        let (lines, height, must_end) = layout(self);
        self.lines = lines;
        self.height = height;
        self.must_end = must_end;
        self.top = self.top.clamp(0, self.max_top());
    }
}

/// The rectangle of button `i`.
pub fn button_rect(i: usize) -> Rect {
    Rect::new(if i == 0 { 8 } else { 164 }, BTN_Y, BTN_W, BTN_H)
}

// ---- the text -----------------------------------------------------------------------------------------

fn put(lines: &mut Vec<Line>, y: &mut i32, face: Face, color: Rgb565, x: i32, s: &str) {
    let font = face.font();
    let h = line_h(face);
    let w = W - (x - X) as u32;
    text::wrap(&font, s, w, &mut |range| {
        lines.push(Line {
            y: *y,
            h,
            x,
            face,
            color,
            text: String::from(&s[range]),
            act: None,
        });
        *y += h;
    });
}

/// A line that hangs: `mark` at the left edge, the text indented.
fn item(lines: &mut Vec<Line>, y: &mut i32, face: Face, mark: &str, s: &str) {
    let first = lines.len();
    put(lines, y, face, TEXT, X + 16, s);
    if let Some(l) = lines.get(first) {
        let m = Line {
            x: X,
            text: String::from(mark),
            ..l.clone()
        };
        lines.insert(first, m);
    }
}

/// Lays out the page `a` is on: the lines, their height, and where those end that must be seen (0 on a
/// page without any).
fn layout(a: &Ask) -> (Vec<Line>, i32, i32) {
    let mut lines = Vec::new();
    let mut y = 4;
    let mut must_end = 0;
    let name = quoted(&a.info.app.name);
    match a.page {
        AskPage::Facts => must_end = facts(a, &name, &mut lines, &mut y),
        AskPage::Question => question(a, &name, &mut lines, &mut y),
        AskPage::Warn => must_end = warn(a, &name, &mut lines, &mut y),
    }
    (lines, y, must_end)
}

/// The first page. Returns where the lines about the permissions end.
fn facts(a: &Ask, name: &str, lines: &mut Vec<Line>, y: &mut i32) -> i32 {
    let info = &a.info;
    put(lines, y, Face::BodyBold, TEXT, X, name);
    let changed = info.app.state == CardAppState::Changed;
    let version = match &info.before {
        Some((old, _)) if changed && *old != info.app.version => {
            fmt!(
                64,
                "Version {old} -> {}   Id: {}",
                info.app.version,
                info.app.id
            )
        }
        _ => fmt!(64, "Version {}   Id: {}", info.app.version, info.app.id),
    };
    put(lines, y, Face::Small, TEXT2, X, &version);
    if a.again {
        put(
            lines,
            y,
            Face::Small,
            CONTACTS,
            X,
            "Older saved data turned up. Nothing was started.",
        );
    }
    if changed {
        put(
            lines,
            y,
            Face::Body,
            CONTACTS,
            X,
            "Changed since you allowed it.",
        );
        if info
            .before
            .as_ref()
            .is_some_and(|(old, _)| *old == info.app.version)
        {
            put(
                lines,
                y,
                Face::Small,
                TEXT2,
                X,
                "Same version number, different files.",
            );
        }
        if info.saved_data.is_some() {
            put(
                lines,
                y,
                Face::Small,
                TEXT,
                X,
                "It can read what the earlier version saved.",
            );
        }
    } else {
        put(
            lines,
            y,
            Face::Body,
            TEXT,
            X,
            "New app. You have not allowed it before.",
        );
    }
    *y += 4;
    let words = perm_words(info.perms);
    if words.is_empty() {
        put(
            lines,
            y,
            Face::Body,
            TEXT,
            X,
            "It asks for nothing special.",
        );
    } else {
        put(lines, y, Face::Small, TEXT2, X, "It asks to:");
        let old = info.before.as_ref().map(|(_, p)| *p);
        let is_new = |perm| changed && old.is_some_and(|o| !o.has(perm));
        // What reads, sends, locates or keeps running, then what is new, then the rest.
        let rank = |perm| match perm {
            Perms::MSG_READ | Perms::MSG_SEND | Perms::LOCATION | Perms::BACKGROUND => 0,
            _ if is_new(perm) => 1,
            _ => 2,
        };
        for r in 0..3 {
            for (perm, text) in words.iter().filter(|(p, _)| rank(*p) == r) {
                let line = if is_new(*perm) {
                    fmt!(96, "NEW: {text}")
                } else {
                    fmt!(96, "{text}")
                };
                item(lines, y, Face::Small, "-", &line);
            }
        }
        for (text, color) in combo_lines(info.perms) {
            put(lines, y, Face::Small, color, X, text);
        }
    }
    let perms_end = *y;
    if changed && old_perms_same(info) {
        put(lines, y, Face::Small, TEXT2, X, "Permissions are the same.");
    }
    put(lines, y, Face::Small, TEXT2, X, ALWAYS);
    perms_end
}

fn old_perms_same(info: &AskInfo) -> bool {
    info.before
        .as_ref()
        .is_some_and(|(_, old)| info.perms.added(*old) == Perms::NONE)
}

fn question(a: &Ask, name: &str, lines: &mut Vec<Line>, y: &mut i32) {
    let bytes = format::bytes(u64::from(a.info.saved_data.unwrap_or(0)));
    put(lines, y, Face::BodyBold, TEXT, X, "Older saved data");
    *y += 2;
    let s = fmt!(
        200,
        "An app with the id {} saved {bytes} on this card before.",
        a.info.app.id
    );
    put(lines, y, Face::Body, TEXT, X, &s);
    put(
        lines,
        y,
        Face::Body,
        TEXT,
        X,
        "A new app with this id could read it, whoever wrote it.",
    );
    *y += 4;
    let ask = fmt!(96, "Delete it, or keep it for {name}?");
    put(lines, y, Face::Small, TEXT2, X, &ask);
}

/// The last page. Returns where the warnings end.
fn warn(a: &Ask, name: &str, lines: &mut Vec<Line>, y: &mut i32) -> i32 {
    let head = fmt!(64, "Before you allow {name}");
    put(lines, y, Face::BodyBold, TEXT, X, &head);
    if a.has_question() {
        // Before the long text: it must be seen without scrolling.
        if a.delete {
            put(
                lines,
                y,
                Face::Small,
                TEXT,
                X,
                "Its old saved data will be deleted.",
            );
        } else {
            put(
                lines,
                y,
                Face::Small,
                CONTACTS,
                X,
                "Its old saved data stays, and it can read it.",
            );
        }
    }
    if a.info.perms.has(Perms::BACKGROUND) {
        // Before the long text, like the line about saved data: it must be seen without scrolling.
        put(
            lines,
            y,
            Face::Small,
            CONTACTS,
            X,
            "It keeps running with the screen off, until you close it.",
        );
    }
    item(lines, y, Face::Body, "1.", "Only install apps you trust.");
    item(
        lines,
        y,
        Face::Body,
        "2.",
        "A full-screen app can imitate device screens.",
    );
    item(
        lines,
        y,
        Face::Body,
        "3.",
        "Never type a passphrase or PIN into an app.",
    );
    let must_end = *y;
    *y += 3;
    let how = if a.info.perms.has(Perms::BACKGROUND) {
        LEAVE_IT
    } else {
        CLOSE_IT
    };
    for text in how {
        put(lines, y, Face::Small, TEXT2, X, text);
    }
    put(
        lines,
        y,
        Face::Small,
        TEXT2,
        X,
        "Allowed until you stop it in App details. If its code changes, you are asked again. \
         Its pictures and data files are not checked.",
    );
    must_end
}

/// How the user closes an app: a line of its own, which shows without scrolling.
const CLOSE_IT: [&str; 2] = [
    "Hold the trackball for 2 s or press Shift+$ to close.",
    "On newer keyboards also Alt+Backspace.",
];
/// How the user leaves an app that may run in the background, and closes it.
const LEAVE_IT: [&str; 2] = [
    "Hold the trackball 1 second to leave the app, 2 seconds to close it.",
    "Shift+$ closes the app you are in, on newer keyboards also Alt+Backspace.",
];

// ---- painting --------------------------------------------------------------------------------------------

/// Paints the approval page: the text, its scrollbar and the two buttons.
pub fn paint(ui: &Ui, p: &mut Paint<'_, '_>, a: &Ask) {
    let ready = a.gate.ready(ui.now_ms) || !a.gated();
    crate::screens::card_apps::paint_lines_in(p, AREA, &a.lines, a.top, a.height, None);
    let labels = a.labels();
    for (i, label) in labels.iter().enumerate() {
        let r = button_rect(i);
        let lit = a.sel == i;
        p.cell(
            r,
            |h| {
                h.str(label).bool(lit).bool(ready);
            },
            |c| {
                // Until input counts, the buttons look asleep.
                if ready {
                    widgets::button(c, r, label, lit, true, theme::APPS);
                } else {
                    c.fill_rect(r, theme::SURFACE);
                    widgets::outline(c, r, theme::FOCUS);
                    widgets::label_center(c, Face::Body, r, label, DIM);
                }
            },
        );
    }
    // The gap between the text and the buttons, and between the buttons.
    let gap = Rect::new(0, BTN_Y - 2, 320, 2 + BTN_H + 2);
    p.cell(
        gap,
        |h| {
            h.u8(0xA3);
        },
        |c| {
            c.fill_rect(Rect::new(0, gap.y, 320, 2), BG);
            c.fill_rect(Rect::new(156, BTN_Y, 8, BTN_H), BG);
            c.fill_rect(Rect::new(0, BTN_Y, 8, BTN_H), BG);
            c.fill_rect(Rect::new(312, BTN_Y, 8, BTN_H), BG);
            c.fill_rect(Rect::new(0, BTN_Y + BTN_H, 320, 2), BG);
        },
    );
}

/// The page that is up while the node reads the app, or saves the choice.
pub fn paint_checking(p: &mut Paint<'_, '_>, _name: &str, saving: bool) {
    let text = if saving {
        "Saving your choice..."
    } else {
        "Checking the app..."
    };
    p.cell(
        CONTENT,
        |h| {
            h.str(text);
        },
        |c| {
            c.fill_rect(CONTENT, BG);
            let h = line_h(Face::Body);
            widgets::label(
                c,
                Face::Body,
                X,
                i32::from(CONTENT.y) + 6,
                h,
                W as i32,
                text,
                TEXT2,
            );
        },
    );
}
