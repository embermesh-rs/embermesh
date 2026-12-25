//! Apps of the card in the Apps section: their rows, the list of allowed apps, the details page
//! of one app, and the sheets that explain.
//!
//! This module only shows what the node says and says what the user asked for. Whether an app
//! is allowed, changed or broken is the node's word ([`crate::model::CardAppState`]); the UI holds
//! no approval logic. Everything is plain text in the words of the design (`phase3-ux.md`), and a
//! state is always a word, never a colour alone.

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;
use core::fmt::Write as _;

use embedded_graphics_core::pixelcolor::Rgb565;
use embedded_graphics_core::prelude::IntoStorage;
use heapless::String as HString;

use crate::app::Ui;
use crate::app::back::{BackEnd, BackNotice, Kept};
use crate::format::{self, fmt};
use crate::geom::Rect;
use crate::model::{
    AllowedApp, AppCmd, AppId, Broken, CardApp, CardAppState, CardState, OpenFail, Opening, Perms,
};
use crate::paint::Paint;
use crate::screens::approve::{self, Ask};
use crate::screens::apps::Row;
use crate::text::{self, Face};
use crate::theme::{self, BG, CONTACTS, CONTENT, ERROR, ROW_H, ROWS, TEXT, TEXT2};
use crate::widgets::{self, rect};

/// The touch target of the "i" box of a row: the whole row height, right of the name.
pub const INFO_W: u16 = 36;
/// Where the "i" box starts.
const INFO_X: u16 = 264;
/// The touch target of the "Close" box of the app that runs in the background.
pub const CLOSE_W: u16 = 56;
/// Where the "Close" box starts: it ends where an "i" box does.
const CLOSE_X: u16 = INFO_X + INFO_W - CLOSE_W;
/// The title of the list of approvals.
pub const ALLOWED_TITLE: &str = "Allowed apps";
/// Height of an action row on the details page: also its touch target.
pub const ACT_H: i32 = 30;
/// Where the text of a page starts and how wide it may be.
const TEXT_X: i32 = 8;
const TEXT_W: u32 = 296;
/// Said when an app can both read messages and offer to send them.
pub const READ_AND_SEND: &str = "A message it offers can contain what it read.";

/// Said when an app can offer to send messages and see where the device is.
pub const LOCATION_AND_SEND: &str = "A message it offers can contain where you are.";
/// Said when an app can read messages, see where the device is and offer to send messages: one
/// line in place of [`READ_AND_SEND`] and [`LOCATION_AND_SEND`].
pub const READ_LOCATION_AND_SEND: &str =
    "A message it offers can contain what it read or where you are.";
/// Said when an app can go on running and record the position.
pub const BACKGROUND_AND_LOCATION: &str = "It can record where you go while it runs.";
/// Said when an app can go on running and read messages.
pub const BACKGROUND_AND_READ: &str = "It can read and keep every new message.";

/// The lines about what permissions mean together, in the order they are shown, with their colour.
/// All of them are warnings: a page shows them before the point that enables Allow.
pub fn combo_lines(p: Perms) -> heapless::Vec<(&'static str, Rgb565), 3> {
    let (read, send, loc) = (
        p.has(Perms::MSG_READ),
        p.has(Perms::MSG_SEND),
        p.has(Perms::LOCATION),
    );
    let bg = p.has(Perms::BACKGROUND);
    let candidates = [
        (read && send && loc, READ_LOCATION_AND_SEND),
        (read && send && !loc, READ_AND_SEND),
        (loc && send && !read, LOCATION_AND_SEND),
        (bg && loc, BACKGROUND_AND_LOCATION),
        (bg && read, BACKGROUND_AND_READ),
    ];
    let mut v = heapless::Vec::new();
    for (on, text) in candidates {
        if on {
            // Three at most: the first three are never true together.
            let _ = v.push((text, CONTACTS));
        }
    }
    v
}

/// What an app always may, whatever it was allowed (see the approval pages).
pub const ALWAYS: &str = "Always: keys, touch, own notes, node name, battery.";

/// A word about the card, in a row of its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    /// The card is being read.
    Reading,
    /// No card in the slot.
    NoCard,
    /// The card cannot be read: the Storage screen says why.
    Unreadable,
    /// The card has no apps.
    Empty,
    /// More apps than the list holds.
    More,
}

impl Status {
    /// Only the row that leads to Storage takes the focus.
    pub fn focusable(self) -> bool {
        self == Status::Unreadable
    }

    /// The first line of the row.
    pub fn title(self) -> &'static str {
        match self {
            Status::Reading => "Reading the card...",
            Status::NoCard => "No card.",
            Status::Unreadable => "Can't read the card",
            Status::Empty => "No apps on the card.",
            Status::More => "More apps not shown",
        }
    }

    /// The second line of the row.
    pub fn blurb(self) -> &'static str {
        match self {
            Status::Reading => "",
            Status::NoCard => "Insert one to find apps.",
            Status::Unreadable => "Enter: see why",
            Status::Empty => "Copy app folders into APPS.",
            Status::More => "32 apps is the most.",
        }
    }
}

/// What the UI knows of the apps of the card, as the node last said.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CardView {
    /// The node opens apps from a card at all.
    pub supported: bool,
    /// [`crate::model::UiNode::card_apps`]'s counter at the last read.
    pub rev: Option<u32>,
    /// The state of the card.
    pub state: Option<CardState>,
    /// The apps, by name.
    pub apps: Vec<CardApp>,
    /// The approvals.
    pub allowed: Vec<AllowedApp>,
    /// WiFi has the memory: no app opens.
    pub wifi: bool,
    /// The page over the list.
    pub page: Page,
    /// What the node last said about opening an app.
    pub opening: Opening,
    /// The app the user asked to open, while the node has it in hand.
    pub trying: Option<(HString<8>, HString<24>)>,
    /// What the UI wants the node to do, sent at the end of the event.
    pub queue: Vec<AppCmd>,
    /// The page about a failure is up: tell the node when it closes.
    pub cancel_on_close: bool,
    /// Ask the node to read the card again at the end of the event.
    pub rescan: bool,
    /// The app that runs in the background, if one does.
    pub kept: Option<Kept>,
    /// Why apps ended there that were not opened since, the oldest first.
    pub(crate) ends: Vec<(AppId, BackEnd)>,
    /// What is still to be said about the app in the background, when the user can see it.
    pub(crate) notice: Option<BackNotice>,
}

/// What lies over the list.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Page {
    /// The list.
    #[default]
    None,
    /// One app.
    Details(Box<Details>),
    /// The approvals.
    Allowed(AllowedList),
    /// The node is reading the app, or saving the choice.
    Checking {
        /// The app's name, or its id.
        name: HString<24>,
        /// The choice is being saved, not the card read.
        saving: bool,
    },
    /// The user is asked.
    Ask(Box<Ask>),
}

/// The list of approvals.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AllowedList {
    /// The focused row.
    pub sel: usize,
    /// The first visible row.
    pub top: usize,
}

/// What a row of the details page does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Act {
    /// Open the app (it asks first when it is new or changed).
    Open {
        /// The app is not allowed yet: the row says so.
        allow: bool,
    },
    /// Bring it back to the front: it runs in the background.
    Return,
    /// Close it: it runs in the background.
    Shut,
    /// Stop allowing it.
    Stop,
    /// Delete what it saved.
    Delete,
}

/// A line of a page that scrolls: text, or an action row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Line {
    /// Top, in the page's own coordinates.
    pub y: i32,
    /// Height.
    pub h: i32,
    /// Left edge of the text.
    pub x: i32,
    /// Face.
    pub face: Face,
    /// Colour.
    pub color: Rgb565,
    /// The text, one wrapped line.
    pub text: String,
    /// The row does this when chosen.
    pub act: Option<Act>,
}

/// The details page of one app.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Details {
    /// The app.
    pub id: HString<8>,
    /// Reached from the list of approvals.
    pub from_allowed: bool,
    /// The focused action row (an index among the actions).
    pub sel: Option<usize>,
    /// Scroll, in pixels.
    pub top: i32,
    /// The page, laid out.
    pub lines: Vec<Line>,
    /// Its height.
    pub height: i32,
}

/// The line height of `face`, with a little air.
pub fn line_h(face: Face) -> i32 {
    i32::from(face.font().line_height()) + 2
}

/// The text a page shows for the name of `app`: its name, or its folder when `APP.CFG` has none.
pub fn display_name(app: &CardApp) -> &str {
    if app.name.is_empty() {
        &app.id
    } else {
        &app.name
    }
}

/// The name `a` was allowed with.
pub fn allowed_name(a: &AllowedApp) -> &str {
    if a.name.is_empty() { &a.id } else { &a.name }
}

// ---- words ----------------------------------------------------------------------------------------

/// The second line of a row.
pub fn blurb(app: &CardApp, wifi: bool) -> &'static str {
    match app.state {
        CardAppState::Broken(b) => broken_blurb(b),
        _ if wifi => "Turn WiFi off to open",
        CardAppState::New => "Not allowed yet",
        CardAppState::Allowed => "Allowed",
        CardAppState::Changed => "Changed since you allowed it",
    }
}

/// What a broken app says in its row.
pub fn broken_blurb(b: Broken) -> &'static str {
    match b {
        Broken::NoCfg => "Broken: APP.CFG missing",
        Broken::BadCfg => "Broken: APP.CFG unreadable",
        Broken::NoMain => "Broken: MAIN.LUA missing",
        Broken::IdMismatch => "Broken: id does not match folder",
        Broken::DuplicateFile => "Broken: two files, one name",
        Broken::TooManyFiles => "Too many files",
        Broken::TooBigCode => "Too big: over 256 KB of code",
        Broken::TooBigMemory => "Too big: wants over 1 MiB",
        Broken::CodeOverMemory => "Broken: code does not fit its memory",
        Broken::NeedsNewer => "Needs a newer EmberMesh",
    }
}

/// What the sheet says about a broken app, and the page of an app that did not open.
pub fn explain(b: Broken) -> &'static str {
    match b {
        Broken::NoCfg => {
            "APP.CFG is missing from this folder. Copy the whole app folder to the card again."
        }
        Broken::BadCfg => "APP.CFG could not be read. Ask the author for a fixed copy.",
        Broken::NoMain => "MAIN.LUA is missing. Copy the whole app folder again.",
        Broken::IdMismatch => {
            "The id in APP.CFG does not match the folder name. Rename the folder."
        }
        Broken::DuplicateFile => {
            "Two files in this folder have the same name. Copy the whole app folder again."
        }
        Broken::TooManyFiles => {
            "Too many files. This node cannot open an app with so many. Ask the author for a \
             smaller copy."
        }
        Broken::TooBigCode => "This app's files are over 256 KB. This node cannot open it.",
        Broken::TooBigMemory => "This app wants over 1 MiB of memory. This node cannot open it.",
        Broken::CodeOverMemory => {
            "Its code does not fit the memory it asks for. Ask the author for a fixed copy."
        }
        Broken::NeedsNewer => "This app needs a newer EmberMesh. Update the firmware to open it.",
    }
}

/// What the page of an app that did not open says.
pub fn fail_text(f: OpenFail) -> &'static str {
    match f {
        OpenFail::Broken(b) => explain(b),
        OpenFail::CardStopped => "The card stopped answering.",
        OpenFail::Busy => "A backup is being written. Try again when it is done.",
        OpenFail::NoMemory => "There is not enough memory to open it.",
        OpenFail::WifiOn => "WiFi is on. Apps and WiFi cannot run together.",
        OpenFail::ListFull => "The list of allowed apps is full.",
        OpenFail::NotSaved => "Your choice could not be saved.",
    }
}

/// What a permission lets an app do, in plain words. The messages come first: they matter most.
pub fn perm_words(p: Perms) -> heapless::Vec<(Perms, &'static str), 8> {
    let all = [
        (Perms::MSG_READ, "Read your messages, old and new."),
        (Perms::MSG_SEND, "Offer to send messages. You OK each one."),
        (Perms::LOCATION, "See exactly where you are, or were last."),
        (Perms::BACKGROUND, "Keep running after you leave it."),
        (
            Perms::FULLSCREEN,
            "Use the whole screen. It can look like a page of this device.",
        ),
        (
            Perms::CONTACTS,
            "See your contacts: names, when last heard, hops.",
        ),
        (Perms::CHANNELS, "See the names of your channels."),
        (Perms::SOUND, "Play sounds. Volume is in Settings."),
    ];
    let mut v = heapless::Vec::new();
    for (bit, words) in all {
        if p.has(bit) {
            let _ = v.push((bit, words));
        }
    }
    v
}

/// The first digits of a hash, as the author may give them.
pub fn hex(b: &[u8; 8]) -> HString<16> {
    let mut s = HString::new();
    for x in b {
        let _ = write!(s, "{x:02X}");
    }
    s
}

// ---- the rows ---------------------------------------------------------------------------------------

impl CardView {
    /// Appends the rows the card adds to the list.
    pub fn rows_into(&self, rows: &mut Vec<Row>) {
        if !self.supported {
            return;
        }
        if !self.allowed.is_empty() {
            rows.push(Row::Allowed);
        }
        match self.state {
            None => {}
            Some(CardState::Reading) => rows.push(Row::Status(Status::Reading)),
            Some(CardState::NoCard) => rows.push(Row::Status(Status::NoCard)),
            Some(CardState::Unreadable) => rows.push(Row::Status(Status::Unreadable)),
            Some(CardState::Ready { more }) => {
                let shown = |i: &usize| !self.is_kept(&self.apps[*i].id);
                rows.extend((0..self.apps.len()).filter(shown).map(Row::Card));
                if more {
                    rows.push(Row::Status(Status::More));
                } else if self.apps.is_empty() {
                    rows.push(Row::Status(Status::Empty));
                }
            }
        }
    }

    /// The app with this id.
    pub fn app(&self, id: &str) -> Option<&CardApp> {
        self.apps.iter().find(|a| a.id == id)
    }

    /// The approval of the app with this id.
    pub fn approval(&self, id: &str) -> Option<&AllowedApp> {
        self.allowed.iter().find(|a| a.id == id)
    }

    /// Whether the app with this id runs in the background.
    pub fn is_kept(&self, id: &str) -> bool {
        self.kept
            .as_ref()
            .is_some_and(|k| k.run().id.as_str() == id)
    }

    /// Whether the card certainly does not have the app with this id now.
    fn is_off_card(&self, id: &str) -> bool {
        match self.state {
            Some(CardState::Ready { more }) => !more && self.app(id).is_none(),
            Some(CardState::NoCard) => true,
            _ => false,
        }
    }

    /// Why the app with this id ended in the background, until it is opened again.
    fn trace(&self, id: &str) -> Option<HString<48>> {
        let end = self.ends.iter().rev().find(|(i, _)| i.as_str() == id)?.1;
        end.trace()
    }

    /// Whether the page over the list is one the user is deciding on.
    pub fn asking(&self) -> bool {
        matches!(self.page, Page::Ask(_))
    }
}

/// The "i" box of a row.
pub fn info_rect(row: Rect) -> Rect {
    Rect::new(INFO_X, row.y, INFO_W, row.h)
}

/// The "Close" box of the row of the app that runs in the background.
pub fn close_rect(row: Rect) -> Rect {
    Rect::new(CLOSE_X, row.y, CLOSE_W, row.h)
}

/// Whether row `i` of the list has an "i" box: an app that can be opened.
pub fn has_info(app: &CardApp) -> bool {
    !matches!(app.state, CardAppState::Broken(_))
}

/// Paints a row that belongs to the card.
pub fn paint_row(ui: &Ui, p: &mut Paint<'_, '_>, r: Rect, row: Row, focused: bool) {
    let card = &ui.apps.card;
    match row {
        Row::Built(_) => {}
        Row::Kept => {
            if let Some(k) = &card.kept {
                let off = card.is_off_card(k.run().id.as_str());
                paint_kept_row(p, r, &k.name, off, focused);
            }
        }
        Row::Allowed => {
            let n = card.allowed.len();
            let blurb = fmt!(24, "{n} allowed");
            simple_row(p, r, focused, ALLOWED_TITLE, &blurb, TEXT, TEXT2, true);
        }
        Row::Status(s) => {
            let color = if s.focusable() { TEXT } else { TEXT2 };
            simple_row(
                p,
                r,
                focused,
                s.title(),
                s.blurb(),
                color,
                TEXT2,
                s.focusable(),
            );
        }
        Row::Card(n) => {
            let Some(app) = card.apps.get(n) else {
                return;
            };
            let trace = card
                .trace(&app.id)
                .filter(|_| app.state == CardAppState::Allowed && !card.wifi);
            paint_app_row(p, r, app, trace.as_deref(), card.wifi, focused);
        }
    }
}

/// The second line of the app that runs in the background.
pub(crate) fn kept_blurb(off_card: bool) -> &'static str {
    if off_card {
        "Running. Not on the card"
    } else {
        "Running. Enter to return"
    }
}

fn paint_kept_row(p: &mut Paint<'_, '_>, r: Rect, name: &str, off_card: bool, focused: bool) {
    let blurb = kept_blurb(off_card);
    p.cell(
        r,
        |h| {
            h.bool(focused).str(name).str(blurb).u8(0xA4);
        },
        |c| {
            widgets::row_frame(c, r, focused, theme::APPS);
            let y = r.y as i32;
            let w = i32::from(CLOSE_X) - 12 - 4;
            widgets::label_at(c, Face::Body, 12, y + 15, w, name, TEXT);
            widgets::label_at(c, Face::Small, 12, y + 31, w, blurb, TEXT2);
            let b = close_rect(r);
            let box_ = rect(b.x as i32 + 3, y + 6, b.w as i32 - 6, 24);
            widgets::outline(c, box_, theme::APPS);
            widgets::label_center(c, Face::Small, box_, "Close", TEXT);
            paint_arrow(c, r, focused);
        },
    );
}

#[allow(clippy::too_many_arguments)] // A row is its text, colours and focus.
fn simple_row(
    p: &mut Paint<'_, '_>,
    r: Rect,
    focused: bool,
    title: &str,
    blurb: &str,
    title_color: Rgb565,
    blurb_color: Rgb565,
    arrow: bool,
) {
    p.cell(
        r,
        |h| {
            h.bool(focused).str(title).str(blurb).bool(arrow);
        },
        |c| {
            widgets::row_frame(c, r, focused, theme::APPS);
            let y = r.y as i32;
            if blurb.is_empty() {
                widgets::label(c, Face::Body, 12, y, r.h as i32, 280, title, title_color);
            } else {
                widgets::label_at(c, Face::Body, 12, y + 15, 280, title, title_color);
                widgets::label_at(c, Face::Small, 12, y + 31, 280, blurb, blurb_color);
            }
            if arrow {
                paint_arrow(c, r, focused);
            }
        },
    );
}

fn paint_arrow(c: &mut crate::canvas::Canvas<'_>, r: Rect, focused: bool) {
    widgets::label_right(
        c,
        Face::Body,
        312,
        r.y as i32,
        ROW_H as i32,
        12,
        ">",
        if focused { theme::APPS } else { TEXT2 },
    );
}

fn paint_app_row(
    p: &mut Paint<'_, '_>,
    r: Rect,
    app: &CardApp,
    trace: Option<&str>,
    wifi: bool,
    focused: bool,
) {
    let name = display_name(app);
    let blurb = trace.unwrap_or_else(|| blurb(app, wifi));
    let info = has_info(app);
    let color = match app.state {
        CardAppState::Changed if !wifi => CONTACTS,
        _ => TEXT2,
    };
    p.cell(
        r,
        |h| {
            h.bool(focused).str(name).str(blurb).bool(info);
        },
        |c| {
            widgets::row_frame(c, r, focused, theme::APPS);
            let y = r.y as i32;
            let w = if info { 244 } else { 280 };
            widgets::label_at(c, Face::Body, 12, y + 15, w, name, TEXT);
            widgets::label_at(c, Face::Small, 12, y + 31, w, blurb, color);
            if info {
                let b = info_rect(r);
                let box_ = rect(b.x as i32 + 8, y + 8, 20, 20);
                let edge = if focused { theme::APPS } else { TEXT2 };
                widgets::outline(c, box_, edge);
                widgets::label_center(c, Face::BodyBold, box_, "i", TEXT);
            }
            paint_arrow(c, r, focused);
        },
    );
}

// ---- the details page -----------------------------------------------------------------------------------

/// How many rows fit under the header of a page that scrolls.
pub const PAGE_H: i32 = CONTENT.h as i32;

fn push_text(
    lines: &mut Vec<Line>,
    y: &mut i32,
    (face, color): (Face, Rgb565),
    (x, w): (i32, u32),
    s: &str,
) {
    let font = face.font();
    let h = line_h(face);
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

/// Lays out the details page of the app `id`, from what the node said.
pub fn layout_details(card: &CardView, id: &str) -> (Vec<Line>, i32) {
    let app = card.app(id);
    let appr = card.approval(id);
    let mut lines = Vec::new();
    let mut y = 6;
    let name = match (app, appr) {
        (Some(a), _) => display_name(a),
        (None, Some(a)) => allowed_name(a),
        (None, None) => id,
    };
    let shown = crate::app::app_page::quoted(name);
    push_text(
        &mut lines,
        &mut y,
        (Face::BodyBold, TEXT),
        (TEXT_X, TEXT_W),
        &shown,
    );
    let version = match (app, appr) {
        (Some(a), _) if !a.version.is_empty() => a.version.as_str(),
        (_, Some(a)) => a.version.as_str(),
        _ => "",
    };
    let ids = if version.is_empty() {
        fmt!(48, "Id {id}")
    } else {
        fmt!(48, "Id {id}   Version {version}")
    };
    push_text(
        &mut lines,
        &mut y,
        (Face::Small, TEXT2),
        (TEXT_X, TEXT_W),
        &ids,
    );
    let kept = card.is_kept(id);
    let (status, color) = match (app.map(|a| a.state), appr) {
        _ if kept => ("Running in the background", TEXT),
        (Some(CardAppState::Broken(b)), _) => (broken_blurb(b), TEXT),
        (Some(CardAppState::Changed), _) => ("Changed: asks again", CONTACTS),
        (Some(CardAppState::Allowed), _) => ("Allowed", TEXT),
        (Some(CardAppState::New), _) => ("Not allowed yet", TEXT),
        (None, Some(_)) => ("Allowed. Not on the card.", TEXT),
        (None, None) => ("Not on the card", TEXT),
    };
    push_text(
        &mut lines,
        &mut y,
        (Face::Body, color),
        (TEXT_X, TEXT_W),
        status,
    );
    y += 8;
    for (act, label) in actions(card, id) {
        lines.push(Line {
            y,
            h: ACT_H,
            x: 12,
            face: Face::Body,
            color: if act == Act::Stop || act == Act::Delete {
                ERROR
            } else {
                TEXT
            },
            text: String::from(label),
            act: Some(act),
        });
        y += ACT_H;
    }
    y += 8;
    if let Some(a) = appr {
        let fp = hex(&a.fingerprint);
        let label = if app.is_some_and(|a| a.state == CardAppState::Changed) {
            fmt!(64, "Fingerprint of what you allowed: {fp}")
        } else {
            fmt!(64, "Fingerprint {fp}")
        };
        push_text(
            &mut lines,
            &mut y,
            (Face::Small, TEXT2),
            (TEXT_X, TEXT_W),
            &label,
        );
        y += 4;
        push_text(
            &mut lines,
            &mut y,
            (Face::Small, TEXT2),
            (TEXT_X, TEXT_W),
            "It can:",
        );
        let perms = card_perms(a.perms);
        if perms.is_empty() {
            push_text(
                &mut lines,
                &mut y,
                (Face::Small, TEXT),
                (TEXT_X + 10, TEXT_W - 10),
                "Nothing special.",
            );
        }
        for (_, words) in perms {
            bullet(&mut lines, &mut y, words);
        }
        for (text, color) in combo_lines(a.perms) {
            push_text(
                &mut lines,
                &mut y,
                (Face::Small, color),
                (TEXT_X, TEXT_W),
                text,
            );
        }
        push_text(
            &mut lines,
            &mut y,
            (Face::Small, TEXT2),
            (TEXT_X, TEXT_W),
            ALWAYS,
        );
        match a.data_bytes {
            Some(0) => {}
            Some(n) => {
                let s = fmt!(40, "Saved data  {}", format::bytes(u64::from(n)));
                push_text(
                    &mut lines,
                    &mut y,
                    (Face::Small, TEXT),
                    (TEXT_X, TEXT_W),
                    &s,
                );
            }
            None => push_text(
                &mut lines,
                &mut y,
                (Face::Small, TEXT2),
                (TEXT_X, TEXT_W),
                "Saved data  checking...",
            ),
        }
    } else if app.is_some_and(has_info) {
        push_text(
            &mut lines,
            &mut y,
            (Face::Small, TEXT2),
            (TEXT_X, TEXT_W),
            "What it asks for is shown when you open it.",
        );
    }
    if kept {
        push_text(
            &mut lines,
            &mut y,
            (Face::Small, TEXT2),
            (TEXT_X, TEXT_W),
            CLOSE_FIRST,
        );
    }
    (lines, y)
}

fn card_perms(p: Perms) -> heapless::Vec<(Perms, &'static str), 8> {
    perm_words(p)
}

fn bullet(lines: &mut Vec<Line>, y: &mut i32, words: &str) {
    let first = lines.len();
    push_text(
        lines,
        y,
        (Face::Small, TEXT),
        (TEXT_X + 10, TEXT_W - 10),
        words,
    );
    if let Some(l) = lines.get(first) {
        // The dash stands left of the first line.
        let dash = Line {
            x: TEXT_X,
            text: String::from("-"),
            ..l.clone()
        };
        lines.insert(first, dash);
    }
}

/// Why the details page of an app that runs offers less.
pub(crate) const CLOSE_FIRST: &str = "Close the app to stop allowing it or delete its data.";

/// The actions the details page offers for this app.
pub fn actions(card: &CardView, id: &str) -> heapless::Vec<(Act, &'static str), 3> {
    let mut v = heapless::Vec::new();
    if card.is_kept(id) {
        let _ = v.push((Act::Return, "Return to it"));
        let _ = v.push((Act::Shut, "Close it"));
        return v;
    }
    let app = card.app(id);
    let appr = card.approval(id);
    if let Some(a) = app
        && has_info(a)
    {
        if a.state == CardAppState::New {
            let _ = v.push((Act::Open { allow: true }, "Open and allow..."));
        } else {
            let _ = v.push((Act::Open { allow: false }, "Open"));
        }
    }
    if appr.is_some() {
        let _ = v.push((Act::Stop, "Stop allowing"));
    }
    if appr.is_some_and(|a| a.data_bytes.is_some_and(|n| n > 0)) {
        let _ = v.push((Act::Delete, "Delete saved data"));
    }
    v
}

/// The action to light when there is none lit, or the one that was is gone: the first that does not
/// remove anything (`Open`), else the one nearest to index `near`. `None` only when there is none.
fn pick(acts: &[(Act, &'static str)], near: usize) -> Option<usize> {
    acts.iter()
        .position(|(a, _)| !matches!(a, Act::Stop | Act::Delete))
        .or_else(|| (!acts.is_empty()).then(|| near.min(acts.len() - 1)))
}

impl Details {
    /// A page for `id`, laid out and with the focus on `Open`, else on the first action. The
    /// actions come right after the status line, so that they show without scrolling.
    pub fn new(card: &CardView, id: &str, from_allowed: bool) -> Self {
        let mut d = Self {
            id: HString::try_from(id).unwrap_or_default(),
            from_allowed,
            sel: None,
            top: 0,
            lines: Vec::new(),
            height: 0,
        };
        d.reflow(card);
        d.sel = pick(&actions(card, id), 0);
        d
    }

    /// Lays the page out again: what the node said has changed. The focus stays on its action.
    pub fn reflow(&mut self, card: &CardView) {
        let kept = self.sel_act(card);
        let (lines, height) = layout_details(card, &self.id);
        self.lines = lines;
        self.height = height;
        let acts = actions(card, &self.id);
        // Where the focus was if that action is still there; else the nearest sensible one, so
        // that a row is lit whenever there is one (Enter does something at once).
        self.sel = kept
            .and_then(|k| acts.iter().position(|(a, _)| *a == k))
            .or_else(|| pick(&acts, self.sel.unwrap_or(0)));
        // Only a focus that moved is brought into view: a reader who scrolled stays where they are.
        if let Some(i) = self.sel.filter(|_| kept != self.sel_act(card)) {
            self.show_act(i);
        }
        self.top = self.top.clamp(0, (self.height - PAGE_H).max(0));
    }

    /// The action the focus rests on.
    pub fn sel_act(&self, card: &CardView) -> Option<Act> {
        actions(card, &self.id).get(self.sel?).map(|(a, _)| *a)
    }

    /// The action rows, with the index of each among the actions.
    pub fn act_lines(&self) -> impl Iterator<Item = (usize, &Line)> {
        self.lines.iter().filter(|l| l.act.is_some()).enumerate()
    }

    /// Scrolls so that action `i` is seen.
    pub fn show_act(&mut self, i: usize) {
        let found = self.act_lines().nth(i).map(|(_, l)| (l.y, l.h));
        if let Some((y, h)) = found {
            if y < self.top {
                self.top = y;
            } else if y + h > self.top + PAGE_H {
                self.top = y + h - PAGE_H;
            }
        }
        self.top = self.top.clamp(0, (self.height - PAGE_H).max(0));
    }

    /// Moves the focus by `d` actions. At an end the page scrolls instead, so that what lies above
    /// the first action can be read.
    pub fn step(&mut self, d: isize, acts: usize) {
        let next = match self.sel {
            None if d > 0 && acts > 0 => Some(0),
            Some(i) => i.checked_add_signed(d).filter(|&n| n < acts),
            None => None,
        };
        match next {
            Some(n) => {
                self.sel = Some(n);
                self.show_act(n);
            }
            None => self.scroll_line(d as i32),
        }
    }

    /// Scrolls by `px` pixels.
    pub fn scroll(&mut self, px: i32) {
        self.top = (self.top + px).clamp(0, (self.height - PAGE_H).max(0));
    }

    /// Scrolls by one line (`dir` is 1 or -1).
    pub fn scroll_line(&mut self, dir: i32) {
        self.top = snap(&self.lines, self.top, dir, (self.height - PAGE_H).max(0));
    }
}

/// The top that is one line further down (`dir` > 0) or up, so that a line starts at the top edge.
pub fn snap(lines: &[Line], top: i32, dir: i32, max: i32) -> i32 {
    let next = if dir > 0 {
        lines.iter().map(|l| l.y).filter(|&y| y > top).min()
    } else {
        lines.iter().map(|l| l.y).filter(|&y| y < top).max()
    };
    next.unwrap_or(if dir > 0 { max } else { 0 }).clamp(0, max)
}

/// Paints the page over the list, if there is one. Returns whether it did.
pub fn paint_page(ui: &Ui, p: &mut Paint<'_, '_>) -> bool {
    match &ui.apps.card.page {
        Page::None => false,
        Page::Details(d) => {
            paint_lines_in(p, CONTENT, &d.lines, d.top, d.height, d.sel);
            true
        }
        Page::Allowed(a) => {
            paint_allowed(ui, p, a);
            true
        }
        Page::Checking { saving, name } => {
            approve::paint_checking(p, name, *saving);
            true
        }
        Page::Ask(ask) => {
            approve::paint(ui, p, ask);
            true
        }
    }
}

/// Paints lines that scroll in `area`, with a scrollbar when they do not fit.
pub fn paint_lines_in(
    p: &mut Paint<'_, '_>,
    area: Rect,
    lines: &[Line],
    top: i32,
    height: i32,
    sel: Option<usize>,
) {
    let scrolls = height > i32::from(area.h);
    p.cell(
        area,
        |h| {
            h.i32(top).i32(height).usize(sel.unwrap_or(usize::MAX));
            for l in lines {
                h.str(&l.text).i32(l.y).i32(l.x).u16(l.color.into_storage());
            }
        },
        |c| {
            c.fill_rect(area, BG);
            let width = if scrolls { 316 } else { 320 };
            let acts: Vec<&Line> = lines.iter().filter(|l| l.act.is_some()).collect();
            for l in lines {
                let y = i32::from(area.y) + l.y - top;
                // A line that is cut by the band's edge is not drawn: half a line reads as a mistake.
                if y < i32::from(area.y) || y + l.h > area.bottom() as i32 {
                    continue;
                }
                if l.act.is_some() {
                    let focused =
                        sel.is_some_and(|i| acts.get(i).is_some_and(|a| core::ptr::eq(*a, l)));
                    let r = rect(0, y, width, l.h);
                    widgets::row_frame(c, r, focused, theme::APPS);
                    widgets::label(c, l.face, l.x, y, l.h, width - 40, &l.text, l.color);
                    let arrow = if focused { theme::APPS } else { TEXT2 };
                    widgets::label_right(c, Face::Body, width - 8, y, l.h, 12, ">", arrow);
                } else {
                    widgets::label(c, l.face, l.x, y, l.h, width - l.x, &l.text, l.color);
                }
            }
        },
    );
    if scrolls {
        let bar = Rect::new(316, area.y, 3, area.h);
        // The thumb moves in rows of 15 px.
        let (total, at, shown) = (
            (height / 15) as usize,
            (top / 15) as usize,
            (i32::from(area.h) / 15) as usize,
        );
        p.cell(
            bar,
            |h| {
                h.usize(total).usize(at);
            },
            |c| widgets::scrollbar(c, bar, total, at, shown, theme::APPS),
        );
    }
}

/// The rectangle an action row of the details page occupies, for a touch.
pub fn act_rect(d: &Details, i: usize) -> Option<Rect> {
    let (_, l) = d.act_lines().nth(i)?;
    let y = CONTENT.y as i32 + l.y - d.top;
    let r = rect(0, y, 320, l.h);
    let band = CONTENT;
    // Only what the band shows can be touched.
    (y >= band.y as i32 && y + l.h <= band.bottom() as i32).then_some(r)
}

// ---- the list of approvals ----------------------------------------------------------------------------

/// Rows of the list of approvals: all of them, as the node gave them.
pub fn allowed_rows(card: &CardView) -> usize {
    card.allowed.len()
}

fn paint_allowed(ui: &Ui, p: &mut Paint<'_, '_>, a: &AllowedList) {
    let card = &ui.apps.card;
    if card.allowed.is_empty() {
        p.cell(
            CONTENT,
            |h| {
                h.u8(0xA1);
            },
            |c| {
                c.fill_rect(CONTENT, BG);
                widgets::label_center(
                    c,
                    Face::Body,
                    Rect::new(0, CONTENT.y + 50, 320, 22),
                    "No allowed apps.",
                    TEXT2,
                );
                widgets::label_center(
                    c,
                    Face::Small,
                    Rect::new(0, CONTENT.y + 74, 320, 18),
                    "Open an app on the card to allow it.",
                    TEXT2,
                );
            },
        );
        return;
    }
    let total = card.allowed.len();
    for (n, (i, app)) in card
        .allowed
        .iter()
        .enumerate()
        .skip(a.top)
        .take(ROWS)
        .enumerate()
    {
        let r = crate::screens::apps::row_rect(n);
        let focused = a.sel == i;
        let name = allowed_name(app);
        let blurb = if app.on_card {
            "On the card"
        } else {
            "Not on the card"
        };
        p.cell(
            r,
            |h| {
                h.bool(focused).str(name).str(blurb);
            },
            |c| {
                widgets::row_frame(c, r, focused, theme::APPS);
                let y = r.y as i32;
                widgets::label_at(c, Face::Body, 12, y + 15, 280, name, TEXT);
                widgets::label_at(c, Face::Small, 12, y + 31, 280, blurb, TEXT2);
                paint_arrow(c, r, focused);
            },
        );
    }
    let used = crate::screens::apps::row_rect(total.saturating_sub(a.top).min(ROWS)).y;
    let rest = Rect::new(0, used, 320, CONTENT.bottom() as u16 - used);
    p.cell(
        rest,
        |h| {
            h.u8(0xA2);
        },
        |c| c.fill_rect(rest, BG),
    );
    if total > ROWS {
        let bar = crate::screens::apps::SCROLLBAR;
        let top = a.top;
        p.cell(
            bar,
            |h| {
                h.usize(total).usize(top);
            },
            |c| widgets::scrollbar(c, bar, total, top, ROWS, theme::APPS),
        );
    }
}

impl AllowedList {
    /// Moves the focus by `d` rows, stopping at both ends.
    pub fn step(&mut self, d: isize, total: usize) {
        self.sel = self
            .sel
            .saturating_add_signed(d)
            .min(total.saturating_sub(1));
        self.follow(total);
    }

    /// Keeps the focus on the page.
    pub fn follow(&mut self, total: usize) {
        self.sel = self.sel.min(total.saturating_sub(1));
        if self.sel < self.top {
            self.top = self.sel;
        } else if self.sel >= self.top + ROWS {
            self.top = self.sel + 1 - ROWS;
        }
        self.top = self.top.min(total.saturating_sub(ROWS));
    }
}

// ---- the sheets ----------------------------------------------------------------------------------------

/// A question or a word on a sheet over the Apps section.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CardDialog {
    /// Why an app cannot open.
    Explain {
        /// The app's name, in quotes, or its folder.
        title: HString<32>,
        /// What is wrong.
        body: &'static str,
    },
    /// WiFi has the memory.
    WifiOn,
    /// All places for approvals are used.
    ListFull,
    /// Stop allowing an app?
    Stop {
        /// The app.
        id: HString<8>,
        /// Its name.
        name: HString<24>,
    },
    /// Delete what an app saved?
    Delete {
        /// The app.
        id: HString<8>,
        /// Its name.
        name: HString<24>,
        /// How much.
        bytes: u32,
    },
    /// Close the app that runs in the background and open another?
    Replace {
        /// The app to open.
        id: HString<8>,
        /// The name of the one that runs.
        first: HString<24>,
        /// The name of the one to open.
        name: HString<24>,
    },
}

/// What a button of a [`CardDialog`] does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CardAct {
    /// Nothing but closing.
    Close,
    /// Show the list of approvals.
    OpenAllowed,
    /// Stop allowing the app.
    Stop,
    /// Delete what the app saved.
    Delete,
    /// Open the app, in place of the one that runs.
    Replace,
}

impl CardDialog {
    /// The sheet that explains a broken app.
    pub fn explain(app: &CardApp, b: Broken) -> Self {
        CardDialog::Explain {
            title: fmt!(32, "{}", crate::app::app_page::quoted(display_name(app))),
            body: explain(b),
        }
    }

    /// The title.
    pub fn title(&self) -> HString<32> {
        match self {
            CardDialog::Explain { title, .. } => title.clone(),
            CardDialog::WifiOn => fmt!(32, "WiFi is on"),
            CardDialog::ListFull => fmt!(32, "Allowed list is full"),
            CardDialog::Stop { .. } => fmt!(32, "Stop allowing?"),
            CardDialog::Delete { .. } => fmt!(32, "Delete saved data?"),
            CardDialog::Replace { .. } => fmt!(32, "Another app is running"),
        }
    }

    /// The paragraph.
    pub fn body(&self) -> HString<208> {
        match self {
            CardDialog::Explain { body, .. } => fmt!(208, "{body}"),
            CardDialog::WifiOn => fmt!(
                208,
                "Apps and WiFi cannot run together. Turn WiFi off in Settings, then open the app."
            ),
            CardDialog::ListFull => fmt!(208, "Remove an app in Allowed apps first."),
            CardDialog::Stop { name, .. } => fmt!(
                208,
                "{} will ask again before it opens. Its saved data stays.",
                crate::app::app_page::quoted(name)
            ),
            CardDialog::Delete { name, .. } => fmt!(
                208,
                "This removes everything {} saved. This cannot be undone.",
                crate::app::app_page::quoted(name)
            ),
            CardDialog::Replace { first, name, .. } => fmt!(
                208,
                "Only one app can run at a time. Close {} and open {}?",
                crate::app::app_page::quoted(first),
                crate::app::app_page::quoted(name)
            ),
        }
    }

    /// Labelled values above the paragraph.
    pub fn lines(&self) -> Vec<(&'static str, HString<40>)> {
        match self {
            CardDialog::Delete { bytes, .. } => {
                alloc::vec![("Saved", fmt!(40, "{}", format::bytes(u64::from(*bytes))))]
            }
            _ => Vec::new(),
        }
    }

    /// The buttons, top to bottom.
    pub fn buttons(&self) -> &'static [&'static str] {
        match self {
            CardDialog::Explain { .. } | CardDialog::WifiOn => &["Close"],
            CardDialog::ListFull => &["Open Allowed apps", "Close"],
            CardDialog::Stop { .. } => &["Stop allowing", "Cancel"],
            CardDialog::Delete { .. } => &["Delete", "Cancel"],
            CardDialog::Replace { .. } => &["Close and open", "Cancel"],
        }
    }

    /// The button that is lit when the sheet opens: the one that does nothing.
    pub fn default_sel(&self) -> usize {
        self.buttons().len() - 1
    }

    /// What button `i` does.
    pub fn act(&self, i: usize) -> CardAct {
        match (self, i) {
            (CardDialog::ListFull, 0) => CardAct::OpenAllowed,
            (CardDialog::Stop { .. }, 0) => CardAct::Stop,
            (CardDialog::Delete { .. }, 0) => CardAct::Delete,
            (CardDialog::Replace { .. }, 0) => CardAct::Replace,
            _ => CardAct::Close,
        }
    }

    /// The colour of the sheet's frame: red where something goes.
    pub fn accent(&self) -> Rgb565 {
        match self {
            CardDialog::Stop { .. } | CardDialog::Delete { .. } => ERROR,
            CardDialog::Explain { .. } | CardDialog::ListFull | CardDialog::Replace { .. } => {
                CONTACTS
            }
            CardDialog::WifiOn => theme::INFO,
        }
    }
}

/// The header of the page over the list, if there is one: where it goes back to, its title and what
/// stands at the right.
pub fn header(ui: &Ui) -> Option<(&'static str, HString<32>, HString<24>)> {
    let card = &ui.apps.card;
    Some(match &card.page {
        Page::None => return None,
        Page::Details(_) => ("Apps", fmt!(32, "Details"), HString::new()),
        Page::Allowed(a) => {
            let n = card.allowed.len();
            let right = if n > ROWS {
                fmt!(24, "{}/{}", a.sel + 1, n)
            } else {
                HString::new()
            };
            ("Apps", fmt!(32, "{ALLOWED_TITLE}"), right)
        }
        Page::Checking { name, .. } => (
            "Apps",
            fmt!(32, "{}", crate::app::app_page::quoted(name)),
            HString::new(),
        ),
        Page::Ask(a) => ("Apps", fmt!(32, "Allow app?"), a.counter()),
    })
}

/// The hint line of the list, for the row the focus rests on.
pub fn list_hint(ui: &Ui) -> &'static str {
    match ui.apps.focused() {
        Some(Row::Kept) => "Enter return   X close   D details   Bksp home",
        Some(Row::Card(n)) => match ui.apps.card.apps.get(n).map(|a| a.state) {
            Some(CardAppState::Broken(_)) => "Enter see why   D details   Bksp home",
            _ => "Enter open   D details   Bksp home",
        },
        Some(Row::Status(_)) => "Enter see why   Up/Down move   Bksp home",
        _ => "Enter open   Up/Down move   Bksp home",
    }
}

/// The hint line of the page over the list.
pub fn hint(ui: &Ui) -> Option<&'static str> {
    Some(match &ui.apps.card.page {
        Page::None => return None,
        Page::Details(_) => "Up/Down move   Enter choose   Bksp back",
        Page::Allowed(_) => "Enter details   Up/Down move   Bksp back",
        Page::Checking { saving: true, .. } => "Please wait",
        Page::Checking { saving: false, .. } => "Please wait   Bksp cancel",
        Page::Ask(a) => a.hint(),
    })
}
