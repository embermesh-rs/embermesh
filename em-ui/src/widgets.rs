//! Stateless drawing helpers shared by the screens.

use embedded_graphics_core::pixelcolor::Rgb565;

use crate::canvas::Canvas;
use crate::format::fmt;
use crate::geom::Rect;
use crate::text::{self, Face};
use crate::theme::{self, BG, DIM, FOCUS, SURFACE, TEXT, TEXT2};

/// Converts to a `u16` coordinate, clamping.
pub fn u(v: i32) -> u16 {
    v.clamp(0, u16::MAX as i32) as u16
}

/// A rectangle from signed parts, clamped to the coordinate range.
pub fn rect(x: i32, y: i32, w: i32, h: i32) -> Rect {
    Rect::new(u(x), u(y), u(w), u(h))
}

/// One line of text starting at `x`, vertically centred in the band `[y, y + h)`, cut with an
/// ellipsis at `max_w`. Returns the end of the text.
// Drawing helpers take the canvas plus a face, a box and the text; a parameter struct would only add noise.
#[allow(clippy::too_many_arguments)]
pub fn label(
    c: &mut Canvas<'_>,
    face: Face,
    x: i32,
    y: i32,
    h: i32,
    max_w: i32,
    s: &str,
    color: Rgb565,
) -> i32 {
    let f = face.font();
    let base = text::baseline_in(&f, y, h);
    text::draw_ellipsized(c, &f, x, base, s, max_w.max(0) as u32, color)
}

/// Like [`label`] but with an explicit baseline (for two-line rows).
// Drawing helpers take the canvas plus a face, a box and the text; a parameter struct would only add noise.
#[allow(clippy::too_many_arguments)]
pub fn label_at(
    c: &mut Canvas<'_>,
    face: Face,
    x: i32,
    baseline: i32,
    max_w: i32,
    s: &str,
    color: Rgb565,
) -> i32 {
    text::draw_ellipsized(c, &face.font(), x, baseline, s, max_w.max(0) as u32, color)
}

/// Text ending at `right`, vertically centred in the band.
// Drawing helpers take the canvas plus a face, a box and the text; a parameter struct would only add noise.
#[allow(clippy::too_many_arguments)]
pub fn label_right(
    c: &mut Canvas<'_>,
    face: Face,
    right: i32,
    y: i32,
    h: i32,
    max_w: i32,
    s: &str,
    color: Rgb565,
) {
    let f = face.font();
    let base = text::baseline_in(&f, y, h);
    text::draw_right(c, &f, right, base, s, max_w.max(0) as u32, color);
}

/// Text centred horizontally in `r` and vertically in its band.
pub fn label_center(c: &mut Canvas<'_>, face: Face, r: Rect, s: &str, color: Rgb565) {
    let f = face.font();
    let w = text::width(&f, s).min(r.w as u32) as i32;
    let x = r.x as i32 + (r.w as i32 - w) / 2;
    let base = text::baseline_in(&f, r.y as i32, r.h as i32);
    text::draw_ellipsized(c, &f, x, base, s, r.w as u32, color);
}

/// Wrapped paragraph centred in `r` (each line centred), vertically centred as a block.
pub fn paragraph_center(c: &mut Canvas<'_>, face: Face, r: Rect, s: &str, color: Rgb565) {
    let f = face.font();
    let max_w = r.w.saturating_sub(16) as u32;
    let lh = f.line_height() as i32 + 2;
    let mut n = 0i32;
    text::wrap(&f, s, max_w, &mut |_| n += 1);
    let top = r.y as i32 + (r.h as i32 - n * lh) / 2;
    let mut i = 0i32;
    text::wrap(&f, s, max_w, &mut |range| {
        let line = &s[range];
        let w = text::width(&f, line) as i32;
        let x = r.x as i32 + (r.w as i32 - w) / 2;
        let base = text::baseline_in(&f, top + i * lh, lh);
        text::draw(c, &f, x, base, line, color);
        i += 1;
    });
}

/// A row background: focus fill and a 2 px bar in the accent colour when focused.
pub fn row_frame(c: &mut Canvas<'_>, r: Rect, focused: bool, accent: Rgb565) {
    c.fill_rect(r, if focused { FOCUS } else { BG });
    if focused {
        c.fill_rect(Rect::new(r.x, r.y, 2, r.h), accent);
    }
}

/// A count badge ending at `right`, centred on the band. Returns its width.
pub fn badge(c: &mut Canvas<'_>, right: i32, y: i32, h: i32, count: u16, accent: Rgb565) -> i32 {
    let s = if count > 99 {
        fmt!(4, "99+")
    } else {
        fmt!(4, "{count}")
    };
    let f = Face::Small.font();
    let w = (text::width(&f, &s) as i32 + 8).max(16);
    let bh = 14;
    let x = right - w;
    let by = y + (h - bh) / 2;
    c.fill_rect(rect(x, by, w, bh), accent);
    // Round the corners off.
    for (cx, cy) in [
        (x, by),
        (x + w - 1, by),
        (x, by + bh - 1),
        (x + w - 1, by + bh - 1),
    ] {
        c.fill_rect(rect(cx, cy, 1, 1), BG);
    }
    let base = text::baseline_in(&f, by, bh);
    let tx = x + (w - text::width(&f, &s) as i32) / 2;
    text::draw(c, &f, tx, base, &s, BG);
    w
}

/// Width of the compact tab badge for `count` (digits capped at `9+`).
pub fn tab_badge_width(count: u16) -> i32 {
    let s = if count > 9 {
        fmt!(4, "9+")
    } else {
        fmt!(4, "{count}")
    };
    (text::width(&Face::Small.font(), &s) as i32 + 4).max(11)
}

/// A compact 12 px badge for the tab strip, ending at `right`, centred on the band.
pub fn tab_badge(c: &mut Canvas<'_>, right: i32, y: i32, h: i32, count: u16, accent: Rgb565) {
    let s = if count > 9 {
        fmt!(4, "9+")
    } else {
        fmt!(4, "{count}")
    };
    let f = Face::Small.font();
    let w = tab_badge_width(count);
    let bh = 12;
    let x = right - w;
    let by = y + (h - bh) / 2;
    c.fill_rect(rect(x, by, w, bh), accent);
    for (cx, cy) in [
        (x, by),
        (x + w - 1, by),
        (x, by + bh - 1),
        (x + w - 1, by + bh - 1),
    ] {
        c.fill_rect(rect(cx, cy, 1, 1), BG);
    }
    let base = text::baseline_in(&f, by, bh);
    let tx = x + (w - text::width(&f, &s) as i32) / 2;
    text::draw(c, &f, tx, base, &s, BG);
}

/// A 3 px scrollbar track with a thumb for `top..top + visible` of `total` items.
pub fn scrollbar(
    c: &mut Canvas<'_>,
    r: Rect,
    total: usize,
    top: usize,
    visible: usize,
    accent: Rgb565,
) {
    c.fill_rect(r, BG);
    if total <= visible || r.h == 0 {
        return;
    }
    c.fill_rect(Rect::new(r.x + r.w / 2, r.y, 1, r.h), SURFACE);
    let h = r.h as usize;
    let thumb = (h * visible / total).max(8).min(h);
    let travel = h - thumb;
    let denom = (total - visible).max(1);
    let off = travel * top.min(total - visible) / denom;
    c.fill_rect(Rect::new(r.x, r.y + off as u16, r.w, thumb as u16), accent);
}

/// A push button: surface fill, accent border when focused.
pub fn button(
    c: &mut Canvas<'_>,
    r: Rect,
    text_s: &str,
    focused: bool,
    enabled: bool,
    accent: Rgb565,
) {
    c.fill_rect(r, if focused { FOCUS } else { SURFACE });
    outline(c, r, if focused { accent } else { FOCUS });
    label_center(c, Face::Body, r, text_s, if enabled { TEXT } else { DIM });
}

/// A chip: a small toggle-like button. `on` fills it with the accent; `focused` outlines it.
pub fn chip(c: &mut Canvas<'_>, r: Rect, text_s: &str, on: bool, focused: bool, accent: Rgb565) {
    c.fill_rect(r, if on { accent } else { SURFACE });
    outline(
        c,
        r,
        if focused {
            TEXT
        } else if on {
            accent
        } else {
            FOCUS
        },
    );
    label_center(c, Face::Body, r, text_s, if on { BG } else { TEXT });
}

/// A 12 px check box at (`x`, `y`), ticked with a filled square.
pub fn checkbox(c: &mut Canvas<'_>, x: i32, y: i32, ticked: bool, accent: Rgb565) {
    outline(c, rect(x, y, 12, 12), if ticked { accent } else { TEXT2 });
    c.fill_rect(rect(x + 1, y + 1, 10, 10), BG);
    if ticked {
        c.fill_rect(rect(x + 3, y + 3, 6, 6), accent);
    }
}

/// Draws a 1 px outline.
pub fn outline(c: &mut Canvas<'_>, r: Rect, color: Rgb565) {
    if r.w < 2 || r.h < 2 {
        c.fill_rect(r, color);
        return;
    }
    c.fill_rect(Rect::new(r.x, r.y, r.w, 1), color);
    c.fill_rect(Rect::new(r.x, r.y + r.h - 1, r.w, 1), color);
    c.fill_rect(Rect::new(r.x, r.y, 1, r.h), color);
    c.fill_rect(Rect::new(r.x + r.w - 1, r.y, 1, r.h), color);
}

/// LoRa signal bars (four, rising) in a 16 x 12 box at `(x, y)`.
pub fn signal_bars(c: &mut Canvas<'_>, x: i32, y: i32, lit: usize, color: Rgb565) {
    for i in 0..4usize {
        let h = 3 + i as i32 * 3;
        let bx = x + i as i32 * 4;
        let col = if i < lit { color } else { FOCUS };
        c.fill_rect(rect(bx, y + 12 - h, 3, h), col);
    }
}

/// A battery icon (18 x 9 body plus a nub) at `(x, y)` filled to `percent`.
pub fn battery_icon(c: &mut Canvas<'_>, x: i32, y: i32, percent: u8, fill: Rgb565) {
    let body = rect(x, y, 18, 9);
    outline(c, body, TEXT2);
    c.fill_rect(rect(x + 18, y + 3, 2, 3), TEXT2);
    // At least one column for any charge, so a low battery still shows its (red) fill.
    let inner = (14 * percent.min(100) as i32 / 100).max(i32::from(percent > 0));
    c.fill_rect(rect(x + 2, y + 2, 14, 5), BG);
    if inner > 0 {
        c.fill_rect(rect(x + 2, y + 2, inner.max(1), 5), fill);
    }
}

/// Section colour for a tab index.
pub fn accent_of(i: usize) -> Rgb565 {
    match i {
        0 => theme::HOME,
        1 => theme::CHATS,
        2 => theme::CONTACTS,
        3 => theme::CHANNELS,
        _ => theme::INFO,
    }
}
