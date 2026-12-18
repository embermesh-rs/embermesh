//! The EmberMesh logo for the boot splash of the COARSE UI: small paletted images embedded in
//! the firmware.
//!
//! Format (`.emi`, all little-endian): the magic `EMI1`, width `u16`, height `u16`, the number of
//! palette colours `u8` (1..=16), a reserved byte, the palette as RGB565 `u16`s, then the pixels
//! as 4-bit palette indices, two per byte (high nibble first), row by row, each row padded to a
//! whole byte. Index 0 is the UI background, so drawing skips it.
//!
//! The images come from `assets/logo/png` through the host-only generator
//! (`cargo run -p em-ui --features logogen --bin logogen`); a test of that feature checks the
//! checked-in files against a fresh run.

use embedded_graphics_core::pixelcolor::Rgb565;
use embedded_graphics_core::pixelcolor::raw::RawU16;

use crate::canvas::Canvas;
use crate::widgets::rect;

/// File magic.
pub const MAGIC: &[u8; 4] = b"EMI1";
/// Bytes before the palette.
pub const HEADER_LEN: usize = 10;
/// Most palette colours (4-bit indices).
pub const MAX_COLORS: usize = 16;

static ICON: &[u8] = include_bytes!("../logo/gen/icon.emi");
static WORDMARK: &[u8] = include_bytes!("../logo/gen/wordmark.emi");

/// The flame icon, 80 x 80.
pub fn icon() -> Image<'static> {
    Image::new(ICON)
}

/// The "EmberMesh" wordmark for dark backgrounds, 216 x 34.
pub fn wordmark() -> Image<'static> {
    Image::new(WORDMARK)
}

/// A zero-copy view of one `.emi` image. Every accessor is bounds-checked, so damaged bytes
/// draw nothing instead of panicking.
#[derive(Clone, Copy, Debug)]
pub struct Image<'a> {
    data: &'a [u8],
}

impl<'a> Image<'a> {
    /// Wraps the bytes (no check; see [`Image::is_valid`]).
    pub const fn new(data: &'a [u8]) -> Self {
        Image { data }
    }

    fn u16_at(&self, i: usize) -> u16 {
        match self.data.get(i..i + 2) {
            Some(b) => u16::from_le_bytes([b[0], b[1]]),
            None => 0,
        }
    }

    /// Width in pixels (0 when the header is damaged).
    pub fn width(&self) -> u16 {
        if self.is_valid() { self.u16_at(4) } else { 0 }
    }

    /// Height in pixels (0 when the header is damaged).
    pub fn height(&self) -> u16 {
        if self.is_valid() { self.u16_at(6) } else { 0 }
    }

    /// Number of palette colours.
    pub fn colors(&self) -> usize {
        self.data.get(8).copied().unwrap_or(0) as usize
    }

    fn row_bytes(&self) -> usize {
        (self.u16_at(4) as usize).div_ceil(2)
    }

    fn pixels_at(&self) -> usize {
        HEADER_LEN + self.colors() * 2
    }

    /// True when the magic, the palette size and the length agree.
    pub fn is_valid(&self) -> bool {
        let n = self.colors();
        self.data.len() >= HEADER_LEN
            && &self.data[..4] == MAGIC
            && (1..=MAX_COLORS).contains(&n)
            && self.data.len() == self.pixels_at() + self.row_bytes() * self.u16_at(6) as usize
    }

    /// Palette colour `i`.
    pub fn color(&self, i: u8) -> Rgb565 {
        Rgb565::from(RawU16::new(self.u16_at(HEADER_LEN + i as usize * 2)))
    }

    /// The palette index of pixel (`x`, `y`), when it is inside a valid image.
    pub fn index(&self, x: u16, y: u16) -> Option<u8> {
        if x >= self.width() || y >= self.height() {
            return None;
        }
        let b = *self
            .data
            .get(self.pixels_at() + y as usize * self.row_bytes() + x as usize / 2)?;
        let i = if x.is_multiple_of(2) {
            b >> 4
        } else {
            b & 0x0F
        };
        (usize::from(i) < self.colors()).then_some(i)
    }

    /// Draws the image with its top left corner at (`x`, `y`), skipping the background (index
    /// 0). Rows outside the canvas clip are skipped; a row is drawn in runs of one colour.
    pub fn draw(&self, c: &mut Canvas<'_>, x: i32, y: i32) {
        let clip = c.clip();
        let (w, h) = (self.width(), self.height());
        for row in 0..h {
            let sy = y + row as i32;
            if sy < clip.y as i32 || sy >= clip.bottom() as i32 {
                continue;
            }
            let mut col = 0u16;
            while col < w {
                let i = self.index(col, row).unwrap_or(0);
                let start = col;
                while col < w && self.index(col, row).unwrap_or(0) == i {
                    col += 1;
                }
                if i != 0 {
                    c.fill_rect(
                        rect(x + start as i32, sy, (col - start) as i32, 1),
                        self.color(i),
                    );
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_images_are_valid_and_small() {
        for (img, w, h) in [(icon(), 80, 80), (wordmark(), 216, 34)] {
            assert!(img.is_valid());
            assert_eq!((img.width(), img.height()), (w, h));
            assert!(img.colors() <= MAX_COLORS);
            assert!(img.data.len() < 4096, "{} bytes", img.data.len());
            // Something other than background is drawn.
            assert!((0..h).any(|y| (0..w).any(|x| img.index(x, y).is_some_and(|i| i != 0))));
        }
    }

    #[test]
    fn damaged_bytes_draw_nothing_and_never_panic() {
        let mut buf = std::vec![0u8; 320 * 240 * 2];
        let mut c = Canvas::new(crate::geom::Rect::SCREEN, &mut buf);
        for bad in [
            &b""[..],
            &b"EMI1"[..],
            &b"EMI1\x02\x00\x02\x00\x00\x00"[..],
            &b"EMI1\x02\x00\x02\x00\x01\x00\x00\x00\xff"[..],
            &b"XXXX\x01\x00\x01\x00\x01\x00\x00\x00\x00"[..],
        ] {
            let img = Image::new(bad);
            assert!(!img.is_valid());
            assert_eq!((img.width(), img.height()), (0, 0));
            assert_eq!(img.index(0, 0), None);
            img.draw(&mut c, 10, 10);
        }
        assert!(buf.iter().all(|&b| b == 0));
        // A valid 1 x 1 image whose pixel uses an index past the palette draws nothing either.
        let odd = b"EMI1\x01\x00\x01\x00\x01\x00\x00\x00\xf0";
        let img = Image::new(odd);
        assert!(img.is_valid());
        assert_eq!(img.index(0, 0), None);
    }
}
