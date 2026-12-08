//! The Home screen.

use crate::app::Ui;
use crate::format::{self, fmt};
use crate::geom::Rect;
use crate::model::{NodeStatus, RadioState};
use crate::paint::Paint;
use crate::text::Face;
use crate::theme::{self, BG, DIM, ERROR, HOME, ROW_H, TEXT, TEXT2};
use crate::widgets::{self, rect};

/// Number of focusable items: Chats, Contacts, Send advert.
pub const ITEMS: usize = 3;

/// Y of the first item row.
pub const ITEM_Y: u16 = 96;
/// The drawn "Send advert" button.
pub const ADVERT_BTN: Rect = Rect::new(80, 198, 160, 24);
/// The touch target of the advert button: 28 px tall and wider than the drawn button.
pub const ADVERT_HIT: Rect = Rect::new(
    ADVERT_BTN.x - ADVERT_HIT_PAD_X,
    ADVERT_BTN.y - 2,
    ADVERT_BTN.w + 2 * ADVERT_HIT_PAD_X,
    ADVERT_BTN.h + 4,
);
const ADVERT_HIT_PAD_X: u16 = 40;

/// The rectangle of Chats (0) or Contacts (1): also their touch target.
pub fn item_rect(i: usize) -> Rect {
    Rect::new(0, ITEM_Y + i as u16 * ROW_H, 320, ROW_H)
}

/// True when the Send advert button is shown.
pub fn advert_available(s: &NodeStatus) -> bool {
    matches!(s.radio.state, RadioState::Ok | RadioState::TxOff)
}

/// The radio summary line and its colour.
fn radio_line(
    s: &NodeStatus,
) -> (
    heapless::String<96>,
    embedded_graphics_core::pixelcolor::Rgb565,
) {
    match s.radio.state {
        RadioState::Starting => (fmt!(96, "Radio starting..."), DIM),
        RadioState::Fault => (fmt!(96, "Radio error"), ERROR),
        st => {
            let mut l: heapless::String<96> = heapless::String::new();
            if let Some(p) = &s.radio.preset {
                let _ = l.push_str(p);
                let _ = l.push(' ');
            }
            let _ = core::fmt::Write::write_fmt(
                &mut l,
                format_args!(
                    "{} SF{} BW{} CR{}",
                    format::mhz(s.radio.freq_khz),
                    s.radio.sf,
                    format::bw_khz(s.radio.bw_hz),
                    s.radio.cr
                ),
            );
            if st == RadioState::TxOff {
                let _ = l.push_str("  TX off");
                (l, TEXT2)
            } else {
                (l, TEXT2)
            }
        }
    }
}

/// Paints the Home content area.
pub fn paint(ui: &Ui, p: &mut Paint<'_, '_>) {
    let Some(s) = ui.status.as_ref() else {
        return;
    };
    // Node name.
    let r = Rect::new(0, 44, 320, 30);
    p.cell(
        r,
        |h| {
            h.str(&s.name);
        },
        |c| {
            widgets::label(
                c,
                Face::LargeBold,
                8,
                r.y as i32,
                r.h as i32,
                304,
                &s.name,
                TEXT,
            );
        },
    );
    // Radio line.
    let (line, col) = radio_line(s);
    let r = Rect::new(0, 74, 320, 20);
    p.cell(
        r,
        |h| {
            h.str(&line);
        },
        |c| {
            widgets::label(c, Face::Small, 8, r.y as i32, r.h as i32, 304, &line, col);
        },
    );
    // Items.
    let items = [
        (
            "Chats",
            fmt!(24, "{}", unread_text(s.unread_total)),
            theme::CHATS,
        ),
        (
            "Contacts",
            fmt!(24, "{} known", s.contacts_known),
            theme::CONTACTS,
        ),
    ];
    for (i, (name, right, accent)) in items.into_iter().enumerate() {
        let focused = ui.home_sel == i;
        let r = item_rect(i);
        p.cell(
            r,
            |h| {
                h.str(name).str(&right).bool(focused);
            },
            |c| {
                widgets::row_frame(c, r, focused, HOME);
                let y = r.y as i32;
                c.fill_rect(rect(12, y + 14, 8, 8), accent);
                widgets::label(c, Face::BodyBold, 28, y, 36, 160, name, TEXT);
                widgets::label_right(c, Face::Small, 296, y, 36, 140, &right, TEXT2);
                widgets::label_right(
                    c,
                    Face::Body,
                    312,
                    y,
                    36,
                    12,
                    ">",
                    if focused { HOME } else { TEXT2 },
                );
            },
        );
    }
    // Last heard.
    let r = Rect::new(0, 168, 320, 28);
    let heard = s.last_heard.as_ref().map(|h| {
        let age = h
            .age_s
            .saturating_add(ui.now_ms.wrapping_sub(ui.status_at_ms) / 1000);
        let a = format::age(Some(age));
        let when = if a.as_str() == "now" {
            fmt!(12, "just now")
        } else {
            fmt!(12, "{a} ago")
        };
        let snr = h.snr_x4.map(|v| fmt!(16, "{} dB", format::db_x4(v)));
        (h.name.clone(), when, snr)
    });
    p.cell(
        r,
        |h| match &heard {
            Some((n, w, snr)) => {
                h.u8(1).str(n).str(w);
                if let Some(s) = snr {
                    h.str(s);
                }
            }
            None => {
                h.u8(0);
            }
        },
        |c| match &heard {
            Some((n, w, snr)) => {
                let y = r.y as i32;
                widgets::label(c, Face::Small, 12, y, 28, 70, "Last heard", TEXT2);
                let end = widgets::label(c, Face::Body, 84, y, 28, 120, n, TEXT);
                let end = widgets::label(c, Face::Small, end + 6, y, 28, 60, w, TEXT2);
                if let Some(s) = snr {
                    widgets::label(c, Face::Small, end + 8, y, 28, 70, s, TEXT2);
                }
            }
            None => {
                widgets::label(
                    c,
                    Face::Small,
                    12,
                    r.y as i32,
                    28,
                    296,
                    "Nothing heard yet",
                    DIM,
                );
            }
        },
    );
    // Advert button.
    if advert_available(s) {
        let r = Rect::new(0, 196, 320, 28);
        let focused = ui.home_sel == 2;
        p.cell(
            r,
            |h| {
                h.bool(focused);
            },
            |c| {
                c.fill_rect(r, BG);
                widgets::button(c, ADVERT_BTN, "Send advert", focused, true, HOME);
            },
        );
    }
}

fn unread_text(n: u16) -> heapless::String<24> {
    if n == 0 {
        fmt!(24, "no unread")
    } else {
        fmt!(24, "{n} unread")
    }
}
