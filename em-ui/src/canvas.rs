//! A software RGB565 canvas over a caller-owned byte buffer.
//!
//! Coordinates are screen coordinates. The canvas covers `area` (a window of the panel, for
//! example one DMA strip) and silently clips every write to it, so the same drawing code renders
//! the full screen or any strip of it with identical pixels.

use core::convert::Infallible;

use embedded_graphics_core::Pixel;
use embedded_graphics_core::draw_target::DrawTarget;
use embedded_graphics_core::geometry::{Dimensions, Point, Size};
use embedded_graphics_core::pixelcolor::raw::RawU16;
use embedded_graphics_core::pixelcolor::{Rgb565, RgbColor};
use embedded_graphics_core::prelude::IntoStorage;
use embedded_graphics_core::primitives::Rectangle;

use crate::geom::Rect;

/// A drawing surface: row-major RGB565, big-endian (the ST7789 byte order), clipped to `area`.
pub struct Canvas<'a> {
    area: Rect,
    clip: Rect,
    buf: &'a mut [u8],
}

impl<'a> Canvas<'a> {
    /// A canvas over `buf` covering the screen window `area`.
    ///
    /// `buf.len()` should be at least `area.w * area.h * 2`. A shorter buffer does not panic: the
    /// area is cut to the whole rows the buffer can hold.
    pub fn new(area: Rect, buf: &'a mut [u8]) -> Self {
        let mut area = area;
        let row = area.w as usize * 2;
        // A zero-width area or an empty buffer leaves nothing to draw on.
        let rows = buf.len().checked_div(row).unwrap_or(0);
        if rows < area.h as usize {
            area.h = rows as u16;
        }
        Canvas {
            area,
            clip: area,
            buf,
        }
    }

    /// The window of the panel this canvas covers.
    pub fn area(&self) -> Rect {
        self.area
    }

    /// The current clip rectangle (always inside [`Canvas::area`]).
    pub fn clip(&self) -> Rect {
        self.clip
    }

    /// Restricts drawing to `r` (intersected with the area) and returns the previous clip, to be
    /// passed to [`Canvas::restore_clip`].
    pub fn set_clip(&mut self, r: Rect) -> Rect {
        let old = self.clip;
        self.clip = r.intersect(&self.area).unwrap_or_default();
        old
    }

    /// Puts back a clip returned by [`Canvas::set_clip`].
    pub fn restore_clip(&mut self, old: Rect) {
        self.clip = old;
    }

    fn index(&self, x: u16, y: u16) -> usize {
        ((y - self.area.y) as usize * self.area.w as usize + (x - self.area.x) as usize) * 2
    }

    /// Fills `r` (clipped) with a solid colour.
    pub fn fill_rect(&mut self, r: Rect, c: Rgb565) {
        let Some(r) = r.intersect(&self.clip) else {
            return;
        };
        let raw = c.into_storage().to_be_bytes();
        for y in r.y..r.y + r.h {
            let start = self.index(r.x, y);
            let end = start + r.w as usize * 2;
            for px in self.buf[start..end].as_chunks_mut::<2>().0 {
                *px = raw;
            }
        }
    }

    /// Reads one pixel; outside the area it returns black.
    pub fn pixel(&self, x: u16, y: u16) -> Rgb565 {
        if !self.area.contains(x as i32, y as i32) {
            return Rgb565::BLACK;
        }
        let i = self.index(x, y);
        let v = u16::from_be_bytes([self.buf[i], self.buf[i + 1]]);
        Rgb565::from(RawU16::new(v))
    }

    fn put(&mut self, x: u16, y: u16, c: Rgb565) {
        let i = self.index(x, y);
        self.buf[i..i + 2].copy_from_slice(&c.into_storage().to_be_bytes());
    }

    /// Blends a 4-bit alpha mask over the buffer using `fg`.
    ///
    /// The mask is `w` x `h` pixels, two pixels per byte (the high nibble is the left pixel), each
    /// row padded to a whole byte, so a row is `(w + 1) / 2` bytes. `(x, y)` is the top-left
    /// corner in screen coordinates and may lie partly outside the clip. Alpha 0 leaves the
    /// pixel alone and 15 writes `fg`. A mask shorter than `w`, `h` imply is drawn as far as it goes.
    pub fn blend_a4(&mut self, x: i16, y: i16, w: u16, h: u16, alpha4: &[u8], fg: Rgb565) {
        let stride = (w as usize).div_ceil(2);
        if stride == 0 || h == 0 {
            return;
        }
        let clip = self.clip;
        let (x, y) = (x as i32, y as i32);
        let y0 = y.max(clip.y as i32);
        let y1 = (y + h as i32).min(clip.bottom() as i32);
        let x0 = x.max(clip.x as i32);
        let x1 = (x + w as i32).min(clip.right() as i32);
        if y0 >= y1 || x0 >= x1 {
            return;
        }
        let (fr, fgc, fb) = (fg.r() as u32, fg.g() as u32, fg.b() as u32);
        for py in y0..y1 {
            let row = (py - y) as usize * stride;
            let Some(src) = alpha4.get(row..row + stride) else {
                break;
            };
            for px in x0..x1 {
                let sx = (px - x) as usize;
                let byte = src[sx / 2];
                let a = if sx.is_multiple_of(2) {
                    byte >> 4
                } else {
                    byte & 0x0F
                } as u32;
                if a == 0 {
                    continue;
                }
                let (ux, uy) = (px as u16, py as u16);
                if a == 15 {
                    self.put(ux, uy, fg);
                    continue;
                }
                let bg = self.pixel(ux, uy);
                let mix = |b: u32, f: u32| ((b * (15 - a) + f * a + 7) / 15) as u8;
                let out = Rgb565::new(
                    mix(bg.r() as u32, fr),
                    mix(bg.g() as u32, fgc),
                    mix(bg.b() as u32, fb),
                );
                self.put(ux, uy, out);
            }
        }
    }
}

impl Dimensions for Canvas<'_> {
    fn bounding_box(&self) -> Rectangle {
        Rectangle::new(
            Point::new(self.area.x as i32, self.area.y as i32),
            Size::new(self.area.w as u32, self.area.h as u32),
        )
    }
}

impl DrawTarget for Canvas<'_> {
    type Color = Rgb565;
    type Error = Infallible;

    fn draw_iter<I>(&mut self, pixels: I) -> Result<(), Self::Error>
    where
        I: IntoIterator<Item = Pixel<Self::Color>>,
    {
        for Pixel(p, c) in pixels {
            if self.clip.contains(p.x, p.y) {
                self.put(p.x as u16, p.y as u16, c);
            }
        }
        Ok(())
    }

    fn fill_solid(&mut self, area: &Rectangle, color: Self::Color) -> Result<(), Self::Error> {
        let tl = area.top_left;
        let (x0, y0) = (tl.x.max(0), tl.y.max(0));
        let x1 = (tl.x as i64 + area.size.width as i64).clamp(0, u16::MAX as i64);
        let y1 = (tl.y as i64 + area.size.height as i64).clamp(0, u16::MAX as i64);
        if x1 > x0 as i64 && y1 > y0 as i64 {
            let r = Rect::new(
                x0.min(u16::MAX as i32) as u16,
                y0.min(u16::MAX as i32) as u16,
                (x1 - x0 as i64) as u16,
                (y1 - y0 as i64) as u16,
            );
            self.fill_rect(r, color);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use alloc::vec;

    use super::*;

    const RED: Rgb565 = Rgb565::new(31, 0, 0);

    #[test]
    fn fill_is_clipped_and_big_endian() {
        let mut buf = vec![0u8; 4 * 3 * 2];
        let mut c = Canvas::new(Rect::new(10, 20, 4, 3), &mut buf);
        c.fill_rect(Rect::new(0, 0, 320, 240), Rgb565::new(0, 0, 31));
        c.fill_rect(Rect::new(12, 21, 100, 100), RED);
        assert_eq!(c.pixel(10, 20), Rgb565::new(0, 0, 31));
        assert_eq!(c.pixel(12, 21), RED);
        assert_eq!(c.pixel(13, 22), RED);
        assert_eq!(c.pixel(11, 22), Rgb565::new(0, 0, 31));
        // Outside the area reads black and never panics.
        assert_eq!(c.pixel(0, 0), Rgb565::BLACK);
        assert_eq!(buf[0], 0x00);
        assert_eq!(buf[1], 0x1F);
    }

    #[test]
    fn short_buffer_shrinks_the_area() {
        let mut buf = vec![0u8; 10 * 2 * 2 + 5];
        let c = Canvas::new(Rect::new(0, 0, 10, 8), &mut buf);
        assert_eq!(c.area().h, 2);
        let mut none: [u8; 0] = [];
        let c = Canvas::new(Rect::new(0, 0, 10, 8), &mut none);
        assert!(c.area().is_empty());
        let c = Canvas::new(Rect::new(0, 0, 0, 8), &mut none);
        assert!(c.area().is_empty());
    }

    #[test]
    fn blend_a4_extremes_and_midpoint() {
        let mut buf = vec![0u8; 4 * 2 * 2];
        let mut c = Canvas::new(Rect::new(0, 0, 4, 2), &mut buf);
        c.fill_rect(Rect::new(0, 0, 4, 2), Rgb565::BLACK);
        // 3 px wide, 2 rows, stride 2: [15,0 | 8,.] / [0,15 | 0,.]
        let mask = [0xF0, 0x80, 0x0F, 0x00];
        c.blend_a4(0, 0, 3, 2, &mask, RED);
        assert_eq!(c.pixel(0, 0), RED);
        assert_eq!(c.pixel(1, 0), Rgb565::BLACK);
        assert_eq!(c.pixel(2, 0).r(), (31 * 8 + 7) / 15);
        assert_eq!(c.pixel(1, 1), RED);
        assert_eq!(
            c.pixel(3, 0),
            Rgb565::BLACK,
            "outside the mask is untouched"
        );
    }

    #[test]
    fn blend_a4_clips_negative_and_far_positions_and_short_masks() {
        let mut buf = vec![0u8; 4 * 4 * 2];
        let mut c = Canvas::new(Rect::new(0, 0, 4, 4), &mut buf);
        let mask = [0xFF; 8];
        c.blend_a4(-1, -2, 4, 4, &mask, RED);
        assert_eq!(c.pixel(0, 0), RED);
        assert_eq!(c.pixel(2, 1), RED);
        assert_eq!(c.pixel(3, 0), Rgb565::BLACK);
        c.blend_a4(i16::MAX, i16::MAX, 8, 8, &mask, RED);
        c.blend_a4(i16::MIN, i16::MIN, 8, 8, &mask, RED);
        // Mask shorter than w*h implies: no panic.
        c.blend_a4(0, 0, 4, 4, &[0xFF], RED);
        c.blend_a4(0, 0, 0, 4, &mask, RED);
    }

    #[test]
    fn clip_limits_writes() {
        let mut buf = vec![0u8; 8 * 8 * 2];
        let mut c = Canvas::new(Rect::new(0, 0, 8, 8), &mut buf);
        let old = c.set_clip(Rect::new(2, 2, 2, 2));
        c.fill_rect(Rect::new(0, 0, 8, 8), RED);
        c.restore_clip(old);
        assert_eq!(c.pixel(1, 1), Rgb565::BLACK);
        assert_eq!(c.pixel(2, 2), RED);
        assert_eq!(c.pixel(4, 4), Rgb565::BLACK);
    }

    #[test]
    fn draw_target_clips() {
        let mut buf = vec![0u8; 4 * 4 * 2];
        let mut c = Canvas::new(Rect::new(4, 4, 4, 4), &mut buf);
        c.draw_iter([
            Pixel(Point::new(4, 4), RED),
            Pixel(Point::new(-1, 3), RED),
            Pixel(Point::new(9, 9), RED),
        ])
        .unwrap();
        assert_eq!(c.pixel(4, 4), RED);
        c.fill_solid(&Rectangle::new(Point::new(-5, -5), Size::new(7, 7)), RED)
            .unwrap();
        c.fill_solid(&Rectangle::new(Point::new(6, 6), Size::new(100, 100)), RED)
            .unwrap();
        assert_eq!(c.pixel(7, 7), RED);
        assert_eq!(c.pixel(5, 5), Rgb565::BLACK);
    }
}
