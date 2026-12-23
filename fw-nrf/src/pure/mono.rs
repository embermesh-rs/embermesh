//! A 1 bit per pixel frame buffer for the 160x80 TFT, with text, dirty-row tracking and the
//! RGB565 row expansion the panel needs.
//!
//! Layout: row major, 20 bytes per row, bit 7 of a byte is the leftmost pixel of its eight. A set
//! bit is a lit (foreground) pixel.
//!
//! Colour (TFT build only) costs no colour buffer: next to the bits the buffer keeps one attribute
//! byte per 4x4 pixel tile (foreground and background palette index, 800 bytes), set from the
//! current pen whenever text or a lit rectangle is drawn, and expanded to RGB565 one row at a time
//! as the row is sent ([`expand_row_attr`]). Colours are therefore per tile: two colours that
//! meet must be a blank cell apart. On the e-paper build the map is empty and nothing is
//! recorded.

use super::font5x7::{CELL_H, CELL_W, GLYPH_W, glyph};
use super::theme::{BLACK, Color, WHITE};

/// Width in pixels: 200 on the T-Echo's e-paper (feature `epd`), 192 on the T-Echo Lite's
/// (feature `epd-192x176`), 160 on the T1's TFT.
pub const WIDTH: usize = if cfg!(feature = "epd-192x176") {
    192
} else if cfg!(feature = "epd") {
    200
} else {
    160
};
/// Height in pixels (200, 176 or 80, as [`WIDTH`]).
pub const HEIGHT: usize = if cfg!(feature = "epd-192x176") {
    176
} else if cfg!(feature = "epd") {
    200
} else {
    80
};
/// Bytes per row.
pub const ROW_BYTES: usize = WIDTH / 8;
/// Bytes per expanded RGB565 row.
pub const RGB_ROW_BYTES: usize = WIDTH * 2;

/// Width of a colour tile in pixels.
pub const TILE_W: usize = 4;
/// Height of a colour tile in pixels.
pub const TILE_H: usize = 4;
/// Colour tiles per row (none on the e-paper build, which is mono).
pub const TILE_COLS: usize = if cfg!(feature = "epd") {
    0
} else {
    WIDTH / TILE_W
};
const TILE_ROWS: usize = if cfg!(feature = "epd") {
    0
} else {
    HEIGHT / TILE_H
};
const TILES: usize = TILE_COLS * TILE_ROWS;
/// The attribute of a tile nothing was drawn on: white on black.
pub const DEFAULT_ATTR: u8 = attr(WHITE, BLACK);

/// A tile attribute: foreground palette index in the high nibble, background in the low.
pub const fn attr(fg: Color, bg: Color) -> u8 {
    (fg & 0x0F) << 4 | (bg & 0x0F)
}

/// The frame buffer: 1600 bytes of bits, 800 of colour tiles (TFT) and the span of rows changed
/// since the last flush.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FrameBuf {
    bits: [u8; ROW_BYTES * HEIGHT],
    /// One attribute per tile, row major.
    attrs: [u8; TILES],
    /// The attribute text and lit rectangles paint.
    pen: u8,
    /// First and last changed row (inclusive); `None` when clean.
    dirty: Option<(u8, u8)>,
}

impl Default for FrameBuf {
    fn default() -> Self {
        Self::new()
    }
}

impl FrameBuf {
    /// A blank (all background) buffer, marked fully dirty so the first flush paints it.
    pub const fn new() -> Self {
        Self {
            bits: [0; ROW_BYTES * HEIGHT],
            attrs: [DEFAULT_ATTR; TILES],
            pen: DEFAULT_ATTR,
            dirty: Some((0, HEIGHT as u8 - 1)),
        }
    }

    /// Sets the pen: the colours text and lit rectangles are drawn in from now on (until
    /// [`clear`](Self::clear)). No effect on the pixels, and none on the e-paper build.
    pub fn set_pen(&mut self, fg: Color, bg: Color) {
        self.pen = attr(fg, bg);
    }

    /// Sets the pen to `fg` on a black background.
    pub fn pen(&mut self, fg: Color) {
        self.set_pen(fg, BLACK);
    }

    /// Gives the tiles touching the rectangle the pen's attribute, clipped to the buffer.
    fn paint(&mut self, x: usize, y: usize, w: usize, h: usize) {
        let x1 = x.saturating_add(w).min(WIDTH);
        let y1 = y.saturating_add(h).min(HEIGHT);
        if TILES == 0 || x >= x1 || y >= y1 {
            return;
        }
        for ty in y / TILE_H..=(y1 - 1) / TILE_H {
            for tx in x / TILE_W..=(x1 - 1) / TILE_W {
                self.attrs[ty * TILE_COLS + tx] = self.pen;
            }
        }
    }

    /// The tile attributes of pixel row `y` (`TILE_COLS` bytes), or `None` past the bottom or on
    /// the mono build.
    pub fn attr_row(&self, y: usize) -> Option<&[u8]> {
        let start = y / TILE_H * TILE_COLS;
        self.attrs
            .get(start..start + TILE_COLS)
            .filter(|a| !a.is_empty())
    }

    fn touch(&mut self, y: usize) {
        // `y < HEIGHT` (80), so it fits a u8.
        let y = y as u8;
        self.dirty = Some(match self.dirty {
            Some((lo, hi)) => (lo.min(y), hi.max(y)),
            None => (y, y),
        });
    }

    /// Marks every row changed.
    pub fn mark_all_dirty(&mut self) {
        self.dirty = Some((0, HEIGHT as u8 - 1));
    }

    /// Takes the changed row span `(first, last)` inclusive, clearing it.
    pub fn take_dirty(&mut self) -> Option<(usize, usize)> {
        self.dirty
            .take()
            .map(|(lo, hi)| (usize::from(lo), usize::from(hi)))
    }

    /// Clears every pixel to the background.
    pub fn clear(&mut self) {
        self.bits.fill(0);
        self.attrs.fill(DEFAULT_ATTR);
        self.pen = DEFAULT_ATTR;
        self.mark_all_dirty();
    }

    /// Sets a pixel; coordinates outside the buffer are ignored.
    pub fn set_pixel(&mut self, x: usize, y: usize, on: bool) {
        if x >= WIDTH || y >= HEIGHT {
            return;
        }
        let byte = &mut self.bits[y * ROW_BYTES + x / 8];
        let mask = 0x80u8 >> (x % 8);
        let before = *byte;
        if on {
            *byte |= mask;
        } else {
            *byte &= !mask;
        }
        if *byte != before {
            self.touch(y);
        }
    }

    /// Reads a pixel; outside the buffer reads as off.
    pub fn pixel(&self, x: usize, y: usize) -> bool {
        x < WIDTH && y < HEIGHT && self.bits[y * ROW_BYTES + x / 8] & (0x80 >> (x % 8)) != 0
    }

    /// Fills the rectangle at `(x, y)` of `w` by `h` pixels, clipped to the buffer. A lit one is
    /// also painted in the pen's colours.
    pub fn fill_rect(&mut self, x: usize, y: usize, w: usize, h: usize, on: bool) {
        self.fill_bits(x, y, w, h, on);
        if on {
            self.paint(x, y, w, h);
        }
    }

    fn fill_bits(&mut self, x: usize, y: usize, w: usize, h: usize, on: bool) {
        for yy in y..y.saturating_add(h).min(HEIGHT) {
            for xx in x..x.saturating_add(w).min(WIDTH) {
                self.set_pixel(xx, yy, on);
            }
        }
    }

    /// Draws `text` with its top left corner at `(x, y)`, each font pixel `scale` by `scale`
    /// pixels (a cell is `6*scale` by `8*scale`), clipped to the buffer; characters outside
    /// printable ASCII show as `?`; the cells are painted in the pen's colours. Returns the x just
    /// after the last cell.
    pub fn text(&mut self, x: usize, y: usize, text: &str, scale: usize) -> usize {
        let scale = scale.max(1);
        let mut cx = x;
        for c in text.chars() {
            if cx >= WIDTH {
                break;
            }
            let g = glyph(c);
            for (col, bits) in g.iter().enumerate().take(GLYPH_W) {
                for row in 0..CELL_H - 1 {
                    if bits >> row & 1 != 0 {
                        self.fill_bits(cx + col * scale, y + row * scale, scale, scale, true);
                    }
                }
            }
            cx += CELL_W * scale;
        }
        // The glyph rows only (the cell's last row is blank).
        self.paint(x, y, cx.saturating_sub(x), (CELL_H - 1) * scale);
        cx
    }

    /// The packed bits of row `y` (`ROW_BYTES` bytes), or `None` past the bottom.
    pub fn row(&self, y: usize) -> Option<&[u8]> {
        self.bits.get(y * ROW_BYTES..(y + 1) * ROW_BYTES)
    }
}

/// Expands one packed row to RGB565, big endian, two bytes per pixel (a set bit is `fg`, a clear
/// bit `bg`): the order the panel takes over SPI. Writes `min(out.len() / 2, bits.len() * 8)`
/// pixels.
pub fn expand_row(bits: &[u8], fg: u16, bg: u16, out: &mut [u8]) {
    let fg = fg.to_be_bytes();
    let bg = bg.to_be_bytes();
    for (i, px) in out
        .as_chunks_mut::<2>()
        .0
        .iter_mut()
        .take(bits.len() * 8)
        .enumerate()
    {
        let on = bits[i / 8] & (0x80 >> (i % 8)) != 0;
        px.copy_from_slice(if on { &fg } else { &bg });
    }
}

/// Expands one packed row to RGB565 like [`expand_row`], but each pixel takes its colours from
/// its tile's attribute in `attrs` (one byte per [`TILE_W`] pixels; a missing one is
/// [`DEFAULT_ATTR`]) and the `palette`.
pub fn expand_row_attr(bits: &[u8], attrs: &[u8], palette: &[u16; 16], out: &mut [u8]) {
    for (i, px) in out
        .as_chunks_mut::<2>()
        .0
        .iter_mut()
        .take(bits.len() * 8)
        .enumerate()
    {
        let a = attrs.get(i / TILE_W).copied().unwrap_or(DEFAULT_ATTR);
        let on = bits[i / 8] & (0x80 >> (i % 8)) != 0;
        let c = if on { a >> 4 } else { a & 0x0F };
        px.copy_from_slice(&palette[usize::from(c)].to_be_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_is_blank_and_fully_dirty() {
        let mut fb = FrameBuf::new();
        assert!((0..HEIGHT).all(|y| fb.row(y).unwrap().iter().all(|&b| b == 0)));
        assert_eq!(fb.take_dirty(), Some((0, HEIGHT - 1)));
        assert_eq!(fb.take_dirty(), None);
    }

    // Written for the 160x80 TFT buffer.
    #[cfg(not(feature = "epd"))]
    #[test]
    fn pixels_round_trip_and_bit_order_is_msb_first() {
        let mut fb = FrameBuf::new();
        fb.set_pixel(0, 0, true);
        fb.set_pixel(159, 79, true);
        fb.set_pixel(9, 3, true);
        assert!(fb.pixel(0, 0) && fb.pixel(159, 79) && fb.pixel(9, 3));
        assert!(!fb.pixel(1, 0));
        assert_eq!(fb.row(0).unwrap()[0], 0x80);
        assert_eq!(fb.row(3).unwrap()[1], 0x40);
        assert_eq!(fb.row(79).unwrap()[ROW_BYTES - 1], 0x01);
        fb.set_pixel(0, 0, false);
        assert!(!fb.pixel(0, 0));
    }

    #[test]
    fn out_of_range_is_ignored() {
        let mut fb = FrameBuf::new();
        fb.take_dirty();
        fb.set_pixel(WIDTH, 0, true);
        fb.set_pixel(0, HEIGHT, true);
        fb.set_pixel(usize::MAX, usize::MAX, true);
        assert!(!fb.pixel(WIDTH, 0) && !fb.pixel(usize::MAX, 0));
        assert_eq!(fb.take_dirty(), None);
        assert!(fb.row(HEIGHT).is_none());
    }

    #[test]
    fn dirty_span_tracks_changed_rows_only() {
        let mut fb = FrameBuf::new();
        fb.take_dirty();
        fb.set_pixel(5, 10, true);
        fb.set_pixel(5, 30, true);
        fb.set_pixel(5, 20, true);
        assert_eq!(fb.take_dirty(), Some((10, 30)));
        // Writing the value a pixel already has changes nothing.
        fb.set_pixel(5, 10, true);
        assert_eq!(fb.take_dirty(), None);
        fb.set_pixel(5, 10, false);
        assert_eq!(fb.take_dirty(), Some((10, 10)));
        fb.clear();
        assert_eq!(fb.take_dirty(), Some((0, HEIGHT - 1)));
    }

    // Written for the 160x80 TFT buffer.
    #[cfg(not(feature = "epd"))]
    #[test]
    fn fill_rect_clips() {
        let mut fb = FrameBuf::new();
        fb.fill_rect(155, 75, 10, 10, true);
        assert!(fb.pixel(155, 75) && fb.pixel(159, 79));
        let lit: usize = (0..HEIGHT)
            .map(|y| {
                fb.row(y)
                    .unwrap()
                    .iter()
                    .map(|b| b.count_ones() as usize)
                    .sum::<usize>()
            })
            .sum();
        assert_eq!(lit, 25);
        fb.fill_rect(usize::MAX, usize::MAX, usize::MAX, usize::MAX, true);
        assert!(!fb.pixel(0, 0));
    }

    #[test]
    fn text_draws_a_glyph_in_its_cell() {
        let mut fb = FrameBuf::new();
        // 'I' is [00 41 7F 41 00]: top row lit in columns 1..=3, the bar is column 2.
        let end = fb.text(2, 1, "I", 1);
        assert_eq!(end, 2 + CELL_W);
        assert!(!fb.pixel(2, 1) && fb.pixel(3, 1) && fb.pixel(4, 1) && fb.pixel(5, 1));
        assert!(fb.pixel(4, 4) && !fb.pixel(3, 4));
        // Row 7 of a cell stays blank (descender row), and so does the spacing column.
        assert!((0..8).all(|x| !fb.pixel(x, 1 + 7)));
        assert!(!fb.pixel(2 + 5, 4));
    }

    #[test]
    fn text_scales_and_advances() {
        let mut fb = FrameBuf::new();
        let end = fb.text(0, 0, "AB", 2);
        assert_eq!(end, 2 * CELL_W * 2);
        // 'A' column 0 is 0x7E: rows 1..=6 lit, doubled.
        assert!(!fb.pixel(0, 1) && fb.pixel(0, 2) && fb.pixel(1, 3) && fb.pixel(1, 13));
        assert!(!fb.pixel(0, 14));
    }

    #[test]
    fn text_clips_at_the_right_edge_and_replaces_non_ascii() {
        let mut fb = FrameBuf::new();
        let long = "W".repeat(40);
        let end = fb.text(0, 0, &long, 1);
        assert!(end >= WIDTH);
        let mut a = FrameBuf::new();
        let mut b = FrameBuf::new();
        a.text(0, 0, "\u{e9}", 1);
        b.text(0, 0, "?", 1);
        assert_eq!(a, b);
        // Start beyond the edge draws nothing and does not panic.
        let mut c = FrameBuf::new();
        c.take_dirty();
        assert_eq!(c.text(WIDTH, 0, "hello", 1), WIDTH);
        assert_eq!(c.text(0, HEIGHT + 5, "hello", 1), 30);
        assert_eq!(c.take_dirty(), None);
    }

    #[test]
    fn expand_row_is_big_endian_rgb565() {
        let bits = [0b1010_0000u8, 0x00];
        let mut out = [0u8; 32];
        expand_row(&bits, 0xFFFF, 0x0000, &mut out);
        assert_eq!(&out[..8], &[0xFF, 0xFF, 0, 0, 0xFF, 0xFF, 0, 0]);
        assert!(out[8..].iter().all(|&b| b == 0));
        expand_row(&[0x80], 0x1234, 0xABCD, &mut out[..4]);
        assert_eq!(&out[..4], &[0x12, 0x34, 0xAB, 0xCD]);
    }

    // Written for the 160x80 TFT buffer.
    #[cfg(not(feature = "epd"))]
    #[test]
    fn expand_row_handles_short_buffers() {
        let mut out = [0xEEu8; 3];
        expand_row(&[0xFF; ROW_BYTES], 0xFFFF, 0, &mut out);
        assert_eq!(out, [0xFF, 0xFF, 0xEE]);
        expand_row(&[], 0xFFFF, 0, &mut out);
        let mut full = [0u8; RGB_ROW_BYTES];
        let fb = {
            let mut f = FrameBuf::new();
            f.set_pixel(159, 0, true);
            f
        };
        expand_row(fb.row(0).unwrap(), 0xFFFF, 0, &mut full);
        assert_eq!(&full[RGB_ROW_BYTES - 2..], &[0xFF, 0xFF]);
        assert_eq!(
            full[..RGB_ROW_BYTES - 2]
                .iter()
                .filter(|&&b| b != 0)
                .count(),
            0
        );
    }

    // Colour tiles exist on the TFT build only.
    #[cfg(not(feature = "epd"))]
    mod colour {
        use super::*;
        use crate::pure::theme::{DIM, ERROR, FAINT, OK, PALETTE};

        fn row_px(fb: &FrameBuf, y: usize) -> std::vec::Vec<u16> {
            let mut out = [0u8; RGB_ROW_BYTES];
            expand_row_attr(
                fb.row(y).unwrap(),
                fb.attr_row(y).unwrap(),
                &PALETTE,
                &mut out,
            );
            out.chunks(2)
                .map(|p| u16::from_be_bytes([p[0], p[1]]))
                .collect()
        }

        #[test]
        fn a_fresh_buffer_is_white_on_black() {
            let mut fb = FrameBuf::new();
            fb.set_pixel(3, 0, true);
            let px = row_px(&fb, 0);
            assert_eq!(px[3], 0xFFFF);
            assert_eq!(px.iter().filter(|&&p| p != 0).count(), 1);
            assert_eq!(fb.attr_row(0).unwrap().len(), TILE_COLS);
            assert!(fb.attr_row(HEIGHT).is_none());
        }

        #[test]
        fn text_takes_the_pen_colour_per_tile() {
            let mut fb = FrameBuf::new();
            fb.pen(OK);
            fb.text(0, 0, "I", 1);
            fb.pen(ERROR);
            fb.text(24, 0, "I", 1);
            // 'I' column 2 is a full bar: x=2 and 26.
            assert_eq!(row_px(&fb, 3)[2], PALETTE[usize::from(OK)]);
            assert_eq!(row_px(&fb, 3)[26], PALETTE[usize::from(ERROR)]);
            // Row 7 of the cell is blank, so it stays black.
            assert!(row_px(&fb, 7).iter().all(|&p| p == 0));
            // Rows 8 and below were not painted.
            assert_eq!(fb.attr_row(8).unwrap()[0], DEFAULT_ATTR);
            assert_eq!(fb.attr_row(0).unwrap()[0], attr(OK, BLACK));
            assert_eq!(fb.attr_row(0).unwrap()[6], attr(ERROR, BLACK));
        }

        #[test]
        fn lit_rects_paint_but_cleared_ones_do_not() {
            let mut fb = FrameBuf::new();
            fb.pen(FAINT);
            fb.fill_rect(0, 16, WIDTH, 1, true);
            assert!(
                fb.attr_row(16)
                    .unwrap()
                    .iter()
                    .all(|&a| a == attr(FAINT, BLACK))
            );
            assert!(
                row_px(&fb, 16)
                    .iter()
                    .all(|&p| p == PALETTE[usize::from(FAINT)])
            );
            assert_eq!(fb.attr_row(20).unwrap()[0], DEFAULT_ATTR);
            fb.pen(DIM);
            fb.fill_rect(0, 40, 8, 8, false);
            assert_eq!(fb.attr_row(40).unwrap()[0], DEFAULT_ATTR);
        }

        #[test]
        fn a_background_colour_fills_the_unlit_pixels_of_a_tile() {
            let mut fb = FrameBuf::new();
            fb.set_pen(WHITE, OK);
            fb.fill_rect(0, 0, 4, 4, true);
            fb.set_pixel(1, 0, false);
            let px = row_px(&fb, 0);
            assert_eq!(
                &px[..4],
                &[0xFFFF, PALETTE[usize::from(OK)], 0xFFFF, 0xFFFF]
            );
        }

        #[test]
        fn pen_and_tiles_reset_on_clear_and_clip_at_the_edges() {
            let mut fb = FrameBuf::new();
            fb.pen(ERROR);
            fb.text(WIDTH - 3, HEIGHT - 3, "WW", 1);
            fb.text(WIDTH + 10, 0, "x", 1);
            fb.fill_rect(usize::MAX, usize::MAX, 5, 5, true);
            let last = fb.attr_row(HEIGHT - 1).unwrap();
            assert_eq!(last[TILE_COLS - 1], attr(ERROR, BLACK));
            fb.clear();
            assert!(
                fb.attr_row(HEIGHT - 1)
                    .unwrap()
                    .iter()
                    .all(|&a| a == DEFAULT_ATTR)
            );
            fb.text(0, 0, "I", 1);
            assert_eq!(fb.attr_row(0).unwrap()[0], DEFAULT_ATTR);
        }

        #[test]
        fn golden_rgb565_row() {
            // Two cells, "I" in green then "I" in amber, one blank cell apart.
            let mut fb = FrameBuf::new();
            fb.pen(OK);
            fb.text(0, 0, "I", 1);
            fb.pen(crate::pure::theme::WARN);
            fb.text(12, 0, "I", 1);
            let px = row_px(&fb, 3);
            let g = 0x07E0;
            let a = 0xFFA0;
            let mut want = [0u16; WIDTH];
            want[2] = g;
            want[14] = a;
            assert_eq!(px, want);
            // Row 0 is the top bar of each I.
            let top = row_px(&fb, 0);
            assert_eq!((top[1], top[2], top[3], top[0]), (g, g, g, 0));
            assert_eq!((top[13], top[14], top[15]), (a, a, a));
        }

        #[test]
        fn short_attr_rows_fall_back_to_the_default() {
            let mut out = [0u8; 16];
            expand_row_attr(&[0xFF], &[], &PALETTE, &mut out);
            assert!(out.iter().all(|&b| b == 0xFF));
            let mut small = [0xEEu8; 3];
            expand_row_attr(&[0xFF; ROW_BYTES], &[attr(OK, BLACK)], &PALETTE, &mut small);
            assert_eq!(small, [0x07, 0xE0, 0xEE]);
        }
    }

    // The e-paper build records no colour.
    #[cfg(feature = "epd")]
    #[test]
    fn mono_build_has_no_colour_map_and_draws_the_same() {
        let mut a = FrameBuf::new();
        let mut b = FrameBuf::new();
        a.pen(crate::pure::theme::ERROR);
        a.text(0, 0, "Hi", 2);
        a.fill_rect(0, 30, 50, 2, true);
        b.text(0, 0, "Hi", 2);
        b.fill_rect(0, 30, 50, 2, true);
        assert!(a.attr_row(0).is_none());
        // The pen is the only difference and it is not part of the picture.
        assert!((0..HEIGHT).all(|y| a.row(y) == b.row(y)));
    }
}
