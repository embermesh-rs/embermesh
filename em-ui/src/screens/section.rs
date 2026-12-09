//! Pieces every COARSE UI section shares: the header with its "‹ Home" back target, the filter
//! pills, and the Apps placeholder page.
//!
//! A section header is the 24 px band under the status bar: a back chevron and the name of the
//! screen it returns to (the 80 x 28 touch target [`BACK_HIT`]), the section title, optional
//! right-hand text or filter pills, and a 2 px underline in the section colour.

use embedded_graphics_core::pixelcolor::Rgb565;

use crate::canvas::Canvas;
use crate::geom::Rect;
use crate::paint::Paint;
use crate::text::{self, Face};
use crate::theme::{BACK_HIT, BG, CONTENT, FOCUS, HEADER, HEADER_HIT, SURFACE, TEXT, TEXT2};
use crate::widgets::{self, rect};

/// X where the section title starts, right of the back target.
pub const TITLE_X: i32 = BACK_HIT.w as i32 + 6;
/// Height of a drawn filter pill.
const PILL_H: i32 = 16;
/// Horizontal padding inside a pill.
const PILL_PAD: i32 = 5;
/// Gap between pills.
const PILL_GAP: i32 = 4;

/// Draws a back chevron ("‹") 5 px wide and 9 px tall, centred on `cy`, starting at `x`.
pub fn chevron(c: &mut Canvas<'_>, x: i32, cy: i32, color: Rgb565) {
    for i in 0..5 {
        // Two pixels thick, so it reads as a stroke at this size.
        c.fill_rect(rect(x + i, cy - i, 2, 1), color);
        c.fill_rect(rect(x + i, cy + i, 2, 1), color);
    }
}

/// What a section header shows.
#[derive(Clone, Copy, Debug)]
pub struct Header<'a> {
    /// Name of the screen the back target returns to ("Home", "Settings", "Radio").
    pub back: &'a str,
    /// Section or page title.
    pub title: &'a str,
    /// Section colour (the underline and the chevron).
    pub accent: Rgb565,
    /// Text at the right end (a state word or a count); ignored when `pills` is set.
    pub right: &'a str,
    /// Filter pills at the right end: the labels, the chosen one, and whether the keyboard focus
    /// is on the pill row.
    pub pills: Option<(&'a [&'a str], usize, bool)>,
}

/// The drawn rectangles of `labels` as pills, right-aligned in the header.
pub fn pill_rects(labels: &[&str]) -> heapless::Vec<Rect, 4> {
    let f = Face::Small.font();
    let mut v: heapless::Vec<Rect, 4> = heapless::Vec::new();
    let total: i32 = labels
        .iter()
        .map(|l| text::width(&f, l) as i32 + 2 * PILL_PAD)
        .sum::<i32>()
        + PILL_GAP * (labels.len() as i32 - 1).max(0);
    let mut x = 316 - total;
    let y = HEADER.y as i32 + (HEADER.h as i32 - 2 - PILL_H) / 2;
    for l in labels {
        let w = text::width(&f, l) as i32 + 2 * PILL_PAD;
        let _ = v.push(rect(x, y, w, PILL_H));
        x += w + PILL_GAP;
    }
    v
}

/// The touch target of pill `i`: its column across the whole header touch band (28 px), widened
/// by half the gap on each side.
pub fn pill_hit(labels: &[&str], i: usize) -> Option<Rect> {
    let r = *pill_rects(labels).get(i)?;
    Some(rect(
        r.x as i32 - PILL_GAP / 2,
        HEADER_HIT.y as i32,
        r.w as i32 + PILL_GAP,
        HEADER_HIT.h as i32,
    ))
}

/// Paints a section header.
pub fn paint_header(p: &mut Paint<'_, '_>, h: &Header<'_>) {
    p.cell(
        HEADER,
        |f| {
            f.str(h.back)
                .str(h.title)
                .u16(embedded_graphics_core::prelude::IntoStorage::into_storage(
                    h.accent,
                ))
                .str(h.right);
            if let Some((labels, sel, focus)) = h.pills {
                for l in labels {
                    f.str(l);
                }
                f.usize(sel).bool(focus);
            }
        },
        |c| draw_header(c, h),
    );
}

fn draw_header(c: &mut Canvas<'_>, h: &Header<'_>) {
    c.fill_rect(HEADER, SURFACE);
    let (y, hh) = (HEADER.y as i32, HEADER.h as i32 - 2);
    // No back target (a screen nothing may leave): no chevron either.
    if !h.back.is_empty() {
        chevron(c, 8, y + hh / 2, h.accent);
    }
    // A page name too long for the back target ("Danger zone") reads "Back" rather than cut.
    let room = BACK_HIT.w as i32 - 22;
    let back = if crate::text::width(&Face::Body.font(), h.back) as i32 > room {
        "Back"
    } else {
        h.back
    };
    widgets::label(c, Face::Body, 18, y, hh, room, back, TEXT2);
    // A hairline between the back target and the title.
    c.fill_rect(rect(BACK_HIT.w as i32, y + 5, 1, hh - 10), FOCUS);
    let right_w = match h.pills {
        Some((labels, sel, focus)) => {
            let rs = pill_rects(labels);
            for (i, (r, l)) in rs.iter().zip(labels.iter()).enumerate() {
                let chosen = i == sel;
                if chosen {
                    c.fill_rect(*r, h.accent);
                } else {
                    c.fill_rect(*r, SURFACE);
                    widgets::outline(c, *r, FOCUS);
                }
                if chosen && focus {
                    widgets::outline(
                        c,
                        rect(
                            r.x as i32 - 1,
                            r.y as i32 - 1,
                            r.w as i32 + 2,
                            r.h as i32 + 2,
                        ),
                        TEXT,
                    );
                }
                widgets::label_center(c, Face::Small, *r, l, if chosen { BG } else { TEXT2 });
            }
            rs.first().map_or(0, |r| 320 - r.x as i32)
        }
        None if !h.right.is_empty() => {
            widgets::label_right(c, Face::Small, 312, y, hh, 120, h.right, TEXT2);
            text::width(&Face::Small.font(), h.right).min(120) as i32 + 8
        }
        None => 0,
    };
    widgets::label(
        c,
        Face::BodyBold,
        TITLE_X,
        y,
        hh,
        320 - TITLE_X - right_w - 8,
        h.title,
        TEXT,
    );
    c.fill_rect(rect(0, y + hh, 320, 2), h.accent);
}

/// Paints a paragraph centred in the content area (empty states, the Apps page).
pub fn paint_message(p: &mut Paint<'_, '_>, msg: &str, color: Rgb565) {
    p.cell(
        CONTENT,
        |h| {
            h.str(msg);
        },
        |c| {
            c.fill_rect(CONTENT, BG);
            widgets::paragraph_center(c, Face::Body, CONTENT, msg, color);
        },
    );
}

/// What the Apps page says until the Lua runtime exists.
pub const APPS_TEXT: &str = "Apps arrive with the Lua runtime";

/// Paints the Apps page body.
pub fn paint_apps(p: &mut Paint<'_, '_>) {
    paint_message(p, APPS_TEXT, TEXT2);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pills_fit_right_of_the_title_and_their_targets_are_28_px() {
        for labels in [
            &["All", "DMs", "Channels"][..],
            &["All", "Rpt", "Comp", "Room"][..],
        ] {
            let rs = pill_rects(labels);
            assert_eq!(rs.len(), labels.len());
            assert!(rs[0].x as i32 > TITLE_X + 60, "{labels:?}: {:?}", rs[0]);
            assert!(rs.last().is_some_and(|r| r.right() <= 316));
            for i in 0..labels.len() {
                let h = pill_hit(labels, i).expect("pill");
                assert!(h.h >= 28);
                assert!(!h.contains(BACK_HIT.x as i32 + 1, h.y as i32 + 1));
            }
            assert!(pill_hit(labels, labels.len()).is_none());
        }
    }
}
