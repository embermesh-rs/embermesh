//! Modal sheets (advert choice, details) and the toast.

use alloc::boxed::Box;
use alloc::vec::Vec;

use embedded_graphics_core::pixelcolor::Rgb565;
use heapless::String as HString;

use crate::format::{self, fmt};
use crate::geom::Rect;
use crate::model::{ContactKind, ContactSummary, ConvId, Delivery, Message, Name, Route};
use crate::paint::Paint;
use crate::screens::lists::path_word;
use crate::text::{self, Face};
use crate::theme::{self, CONTENT, ERROR, FOCUS, SURFACE, TAB_HIT_GROW, TABS, TEXT, TEXT2};
use crate::widgets::{self, rect};

/// How long a toast stays, in ms.
pub const TOAST_MS: u32 = 4000;

/// Sheet width.
const SHEET_W: i32 = 264;
/// Space above the title.
const SHEET_PAD_TOP: i32 = 8;
/// Height of the title band.
const TITLE_H: i32 = 26;
/// Height of a detail line and of the note.
const LINE_H: i32 = 18;
/// Gap before the buttons and after the last one.
const BTN_GAP: i32 = 6;
/// Distance from one button to the next; also the height of its touch target.
const BTN_PITCH: i32 = 28;
/// Height of a drawn button.
const BTN_H: i32 = 24;
/// Inset of the title, lines and buttons from the sheet edge.
const SHEET_INSET: i32 = 12;

/// The toast band.
pub const TOAST: Rect = Rect::new(0, TABS.y, 320, 28);
/// Touch target of the toast: the band grown up into the status bar.
pub const TOAST_HIT: Rect = Rect::new(0, TOAST.y - TAB_HIT_GROW, 320, TOAST.h + TAB_HIT_GROW);
/// Touches this soon after a toast appeared are swallowed, so a tap meant for what was under it
/// does not hit the toast.
pub const TOAST_GUARD_MS: u32 = 300;

/// Where a touch landed relative to a sheet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SheetHit {
    /// Outside the sheet.
    Outside,
    /// On the sheet but not on a button.
    Body,
    /// On button `i`.
    Button(usize),
}

/// A modal sheet over the current screen.
#[derive(Clone, Debug)]
pub enum Sheet {
    /// Zero-hop / Flood / Cancel.
    Advert {
        /// Highlighted button.
        sel: usize,
    },
    /// Details of one message, with Retry for a failed own DM.
    Message {
        /// The message.
        msg: Box<Message>,
        /// Highlighted button.
        sel: usize,
    },
    /// Read-only details of a contact.
    Contact {
        /// The contact.
        contact: Box<ContactSummary>,
    },
}

/// What a sheet button does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    /// Send a zero-hop advert.
    ZeroHop,
    /// Send a flood advert.
    Flood,
    /// Retry the failed message.
    Retry,
    /// Dismiss.
    Close,
}

struct Button {
    label: &'static str,
}

struct View {
    title: HString<32>,
    lines: Vec<(&'static str, HString<40>)>,
    note: Option<&'static str>,
    buttons: Vec<Button>,
    sel: usize,
    accent: Rgb565,
}

fn kind_word(k: ContactKind) -> &'static str {
    match k {
        ContactKind::Companion => "Companion",
        ContactKind::Repeater => "Repeater",
        ContactKind::Room => "Room",
        ContactKind::Sensor => "Sensor",
        ContactKind::Unknown => "Unknown",
    }
}

fn delivery_word(d: Delivery) -> &'static str {
    match d {
        Delivery::Sending => "Sending",
        Delivery::Sent => "Sent",
        Delivery::Repeated => "Repeated",
        Delivery::Acked => "Acked",
        Delivery::Failed => "Failed",
    }
}

impl Sheet {
    /// Whether a message sheet offers Retry.
    pub fn can_retry(m: &Message) -> bool {
        m.outgoing && m.delivery == Some(Delivery::Failed) && matches!(m.conv, ConvId::Dm(_))
    }

    /// Highlighted button index.
    pub fn sel(&self) -> usize {
        match self {
            Sheet::Advert { sel } | Sheet::Message { sel, .. } => *sel,
            Sheet::Contact { .. } => 0,
        }
    }

    /// Moves the highlight, without wrapping.
    pub fn step(&mut self, d: isize) {
        let n = self.view_buttons();
        match self {
            Sheet::Advert { sel } | Sheet::Message { sel, .. } => {
                *sel = sel.saturating_add_signed(d).min(n.saturating_sub(1));
            }
            Sheet::Contact { .. } => {}
        }
    }

    fn view_buttons(&self) -> usize {
        match self {
            Sheet::Advert { .. } => 3,
            Sheet::Message { msg, .. } => 1 + usize::from(Sheet::can_retry(msg)),
            Sheet::Contact { .. } => 1,
        }
    }

    /// The action of the highlighted button.
    pub fn chosen(&self) -> Action {
        match self {
            Sheet::Advert { sel } => match sel {
                0 => Action::ZeroHop,
                1 => Action::Flood,
                _ => Action::Close,
            },
            Sheet::Message { msg, sel } => {
                if Sheet::can_retry(msg) && *sel == 0 {
                    Action::Retry
                } else {
                    Action::Close
                }
            }
            Sheet::Contact { .. } => Action::Close,
        }
    }

    fn view(&self) -> View {
        match self {
            Sheet::Advert { sel } => View {
                title: fmt!(32, "Send advert"),
                lines: Vec::new(),
                note: Some("Flood costs more airtime."),
                buttons: alloc::vec![
                    Button { label: "Zero-hop" },
                    Button { label: "Flood" },
                    Button { label: "Cancel" },
                ],
                sel: *sel,
                accent: theme::HOME,
            },
            Sheet::Message { msg, sel } => {
                let mut lines = Vec::new();
                lines.push(("Time", fmt!(40, "{}", format::date_time(msg.time))));
                let route = match msg.route {
                    Route::Direct => fmt!(40, "Direct"),
                    Route::Flood { hops: 1 } => fmt!(40, "Flood, 1 hop"),
                    Route::Flood { hops } => fmt!(40, "Flood, {hops} hops"),
                    Route::Unknown => fmt!(40, "Unknown"),
                };
                if !(msg.outgoing && msg.route == Route::Unknown) {
                    lines.push(("Route", route));
                }
                if let Some(s) = msg.snr_x4 {
                    lines.push(("SNR", fmt!(40, "{} dB", format::db_x4(s))));
                }
                if let Some(d) = msg.delivery {
                    lines.push(("Status", fmt!(40, "{}", delivery_word(d))));
                }
                let mut buttons = Vec::new();
                if Sheet::can_retry(msg) {
                    buttons.push(Button { label: "Retry" });
                }
                buttons.push(Button { label: "Close" });
                View {
                    title: fmt!(32, "Message"),
                    lines,
                    note: msg.sent_as_flood.then_some("No path. Sent as flood."),
                    buttons,
                    sel: *sel,
                    accent: theme::CHATS,
                }
            }
            Sheet::Contact { contact: c } => {
                let mut lines = Vec::new();
                lines.push(("Name", fmt!(40, "{}", c.name)));
                lines.push(("Kind", fmt!(40, "{}", kind_word(c.kind))));
                lines.push(("Path", fmt!(40, "{}", path_word(c.path))));
                lines.push((
                    "Heard",
                    match c.last_heard_age_s {
                        None => fmt!(40, "never"),
                        Some(a) => fmt!(40, "{} ago", format::age(Some(a))),
                    },
                ));
                lines.push(("Key", format::hex_groups::<40>(&c.key_prefix8)));
                View {
                    title: fmt!(32, "Contact"),
                    lines,
                    note: None,
                    buttons: alloc::vec![Button { label: "Close" }],
                    sel: 0,
                    accent: theme::CONTACTS,
                }
            }
        }
    }

    /// Top of the first button for a sheet of the given contents whose top edge is `sheet_y`.
    fn buttons_top(v: &View, sheet_y: i32) -> i32 {
        sheet_y
            + SHEET_PAD_TOP
            + TITLE_H
            + v.lines.len() as i32 * LINE_H
            + if v.note.is_some() { LINE_H } else { 0 }
            + BTN_GAP
    }

    fn rect_for(v: &View) -> Rect {
        let h = Self::buttons_top(v, 0) + v.buttons.len() as i32 * BTN_PITCH + BTN_GAP;
        let y = CONTENT.y as i32 + (CONTENT.h as i32 - h) / 2;
        rect((320 - SHEET_W) / 2, y, SHEET_W, h)
    }

    /// Moves the highlight to button `i` (clamped to the buttons that exist).
    pub fn set_sel(&mut self, i: usize) {
        let n = self.view_buttons();
        match self {
            Sheet::Advert { sel } | Sheet::Message { sel, .. } => {
                *sel = i.min(n.saturating_sub(1));
            }
            Sheet::Contact { .. } => {}
        }
    }

    /// What a touch at (`x`, `y`) lands on. A button touch target is its full 28 px pitch across
    /// the whole sheet width.
    pub fn hit(&self, x: u16, y: u16) -> SheetHit {
        let v = self.view();
        let r = Self::rect_for(&v);
        if !r.contains(x as i32, y as i32) {
            return SheetHit::Outside;
        }
        let rel = y as i32 - Self::buttons_top(&v, r.y as i32);
        if rel >= 0 {
            let i = (rel / BTN_PITCH) as usize;
            if i < v.buttons.len() {
                return SheetHit::Button(i);
            }
        }
        SheetHit::Body
    }
}

/// Paints a sheet.
pub fn paint_sheet(p: &mut Paint<'_, '_>, sheet: &Sheet) {
    let v = sheet.view();
    let r = Sheet::rect_for(&v);
    p.cell(
        r,
        |h| {
            h.str(&v.title).usize(v.sel);
            for (k, val) in &v.lines {
                h.str(k).str(val);
            }
            for b in &v.buttons {
                h.str(b.label);
            }
        },
        |c| {
            c.fill_rect(r, SURFACE);
            widgets::outline(c, r, v.accent);
            let (x, mut y) = (r.x as i32 + SHEET_INSET, r.y as i32 + SHEET_PAD_TOP);
            let inner = r.w as i32 - 2 * SHEET_INSET;
            widgets::label(c, Face::BodyBold, x, y, TITLE_H, inner, &v.title, TEXT);
            y += TITLE_H;
            for (k, val) in &v.lines {
                widgets::label(c, Face::Small, x, y, LINE_H, 52, k, TEXT2);
                let mono = *k == "Key";
                widgets::label(
                    c,
                    if mono { Face::Mono } else { Face::Body },
                    x + 56,
                    y,
                    LINE_H,
                    inner - 56,
                    val,
                    TEXT,
                );
                y += LINE_H;
            }
            if let Some(n) = v.note {
                widgets::label(c, Face::Small, x, y, LINE_H, inner, n, TEXT2);
                y += LINE_H;
            }
            y += BTN_GAP;
            for (i, b) in v.buttons.iter().enumerate() {
                let br = rect(x, y, inner, BTN_H);
                widgets::button(c, br, b.label, i == v.sel, true, v.accent);
                y += BTN_PITCH;
            }
        },
    );
}

/// A short-lived banner over the tab strip.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Toast {
    /// Chat to open on Enter/click, for a message toast.
    pub conv: Option<ConvId>,
    /// Bold first part (sender or headline).
    pub title: Name,
    /// Second part.
    pub text: HString<48>,
    /// Draw in the error colour.
    pub error: bool,
    /// Absolute time (ms) to disappear.
    pub until_ms: u32,
}

/// Paints the toast.
pub fn paint_toast(p: &mut Paint<'_, '_>, t: &Toast) {
    let r = TOAST;
    p.cell(
        r,
        |h| {
            h.str(&t.title)
                .str(&t.text)
                .bool(t.error)
                .bool(t.conv.is_some());
        },
        |c| {
            let accent = if t.error { ERROR } else { theme::CHATS };
            c.fill_rect(r, FOCUS);
            c.fill_rect(Rect::new(r.x, r.y, 4, r.h), accent);
            c.fill_rect(Rect::new(r.x, r.y + r.h - 1, r.w, 1), accent);
            let hint_w = if t.conv.is_some() {
                let f = Face::Small.font();
                let w = text::width(&f, "Enter: open") as i32;
                widgets::label_right(
                    c,
                    Face::Small,
                    312,
                    r.y as i32,
                    r.h as i32 - 1,
                    w,
                    "Enter: open",
                    TEXT2,
                );
                w + 12
            } else {
                0
            };
            let avail = 320 - 12 - 8 - hint_w;
            let bold = Face::BodyBold.font();
            let tw = (text::width(&bold, &t.title) as i32).min(avail * 2 / 3);
            let end = widgets::label(
                c,
                Face::BodyBold,
                12,
                r.y as i32,
                r.h as i32 - 1,
                tw,
                &t.title,
                TEXT,
            );
            if !t.text.is_empty() {
                widgets::label(
                    c,
                    Face::Small,
                    end + 8,
                    r.y as i32,
                    r.h as i32 - 1,
                    (avail - (end - 12) - 8).max(0),
                    &t.text,
                    TEXT2,
                );
            }
        },
    );
}
