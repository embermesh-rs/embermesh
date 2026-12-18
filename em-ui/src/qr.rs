//! QR codes on the screen: the web-upload address as a code a phone can scan.
//!
//! Encoding is Nayuki's `qrcodegen-no-heap` (no allocation, no `unsafe`): the smallest version
//! up to [`MAX_VERSION`] at error correction level M or better. The modules are kept as one bit
//! each in a [`QrBits`], which is what the screen draws from; the encoder's work buffers live on
//! the stack and are wiped after use. The address carries the window's code, so [`QrBits`] is
//! wiped when dropped and its `Debug` shows only its size.
//!
//! [`paint`] draws black modules on white with the standard quiet zone of [`QUIET`] modules, each
//! module a whole number of pixels: a phone reads it from about 30 cm at 4 or 5 px a module.

use core::fmt;

use embedded_graphics_core::pixelcolor::Rgb565;
use qrcodegen_no_heap::{QrCode, QrCodeEcc, Version};
use zeroize::Zeroize;

use crate::canvas::Canvas;
use crate::geom::Rect;
use crate::theme::rgb;

/// The largest version encoded: 41 modules a side, up to 106 bytes at level M (a web-upload
/// address is about 34).
pub const MAX_VERSION: u8 = 6;
/// Modules a side of [`MAX_VERSION`].
pub const MAX_SIZE: usize = 17 + 4 * MAX_VERSION as usize;
/// Light modules around the code, a side (the standard's quiet zone).
pub const QUIET: u16 = 4;
/// The encoder's buffer length for [`MAX_VERSION`].
const BUF: usize = Version::new(MAX_VERSION).buffer_len();
/// A dark module.
pub const DARK: Rgb565 = rgb(0, 0, 0);
/// A light module and the quiet zone.
pub const LIGHT: Rgb565 = rgb(0xFF, 0xFF, 0xFF);

const _: () = assert!(MAX_SIZE <= 64, "a row is one u64");

/// An encoded QR code: `size` modules a side, one bit each (bit `x` of row `y`, set when dark).
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct QrBits {
    size: u8,
    version: u8,
    rows: [u64; MAX_SIZE],
}

impl QrBits {
    /// Encodes `text` (byte mode for an address), or `None` when it does not fit
    /// [`MAX_VERSION`].
    pub fn encode(text: &str) -> Option<Self> {
        let mut temp = [0u8; BUF];
        let mut out = [0u8; BUF];
        let bits = QrCode::encode_text(
            text,
            &mut temp,
            &mut out,
            QrCodeEcc::Medium,
            Version::MIN,
            Version::new(MAX_VERSION),
            None,
            true,
        )
        .ok()
        .map(|qr| {
            // The encoder keeps its sizes within MAX_VERSION: 21 to 41 modules.
            let size = qr.size().clamp(0, MAX_SIZE as i32);
            let mut rows = [0u64; MAX_SIZE];
            for (y, row) in rows.iter_mut().enumerate().take(size as usize) {
                for x in 0..size {
                    if qr.get_module(x, y as i32) {
                        *row |= 1 << x;
                    }
                }
            }
            QrBits {
                size: size as u8,
                version: qr.version().value(),
                rows,
            }
        });
        temp.zeroize();
        out.zeroize();
        bits
    }

    /// Modules a side.
    pub fn size(&self) -> u16 {
        u16::from(self.size)
    }

    /// The QR version (1 to [`MAX_VERSION`]).
    pub fn version(&self) -> u8 {
        self.version
    }

    /// Whether the module at (`x`, `y`) is dark; outside the code (the quiet zone) is light.
    pub fn dark(&self, x: u16, y: u16) -> bool {
        x < self.size()
            && self
                .rows
                .get(usize::from(y))
                .is_some_and(|r| r >> x & 1 == 1)
    }

    /// Side in pixels of the code with its quiet zone at `scale` pixels a module.
    pub fn side(&self, scale: u16) -> u16 {
        (self.size() + 2 * QUIET) * scale
    }

    /// The largest whole number of pixels a module that fits the code with its quiet zone in
    /// `max_side` pixels, at most `max_scale`; 0 when not even one pixel fits.
    pub fn scale_for(&self, max_side: u16, max_scale: u16) -> u16 {
        (max_side / (self.size() + 2 * QUIET)).min(max_scale)
    }
}

impl Drop for QrBits {
    fn drop(&mut self) {
        self.rows.zeroize();
    }
}

impl fmt::Debug for QrBits {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("QrBits")
            .field("version", &self.version)
            .field("size", &self.size)
            .finish_non_exhaustive()
    }
}

/// Draws `bits` with its quiet zone, its top-left corner at (`x`, `y`), `scale` pixels a module:
/// a light square, then each run of dark modules of a row as one rectangle.
pub fn paint(c: &mut Canvas<'_>, bits: &QrBits, x: u16, y: u16, scale: u16) {
    let side = bits.side(scale);
    c.fill_rect(Rect::new(x, y, side, side), LIGHT);
    let x0 = x + QUIET * scale;
    let y0 = y + QUIET * scale;
    for my in 0..bits.size() {
        let mut mx = 0;
        while mx < bits.size() {
            if !bits.dark(mx, my) {
                mx += 1;
                continue;
            }
            let start = mx;
            while mx < bits.size() && bits.dark(mx, my) {
                mx += 1;
            }
            c.fill_rect(
                Rect::new(
                    x0 + start * scale,
                    y0 + my * scale,
                    (mx - start) * scale,
                    scale,
                ),
                DARK,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::format;
    use alloc::string::String;
    use alloc::vec;

    /// Renders `bits` at `scale` into a greyscale image and reads it back with an independent
    /// decoder (`rqrr`).
    fn decode(bits: &QrBits, scale: u16) -> String {
        let side = usize::from(bits.side(scale));
        let mut buf = vec![0u8; side * side * 2];
        let mut c = Canvas::new(Rect::new(0, 0, side as u16, side as u16), &mut buf);
        paint(&mut c, bits, 0, 0, scale);
        let mut img = rqrr::PreparedImage::prepare_from_greyscale(side, side, |x, y| {
            if c.pixel(x as u16, y as u16) == DARK {
                0
            } else {
                255
            }
        });
        let grids = img.detect_grids();
        assert_eq!(grids.len(), 1, "one code");
        grids[0].decode().expect("decodes").1
    }

    #[test]
    fn a_web_address_round_trips() {
        for url in [
            "http://192.168.1.50/u#K7QM-2XPA",
            "http://255.255.255.255/u#ZZZZ-ZZZZ",
            "http://10.0.0.5/u#0000-0000",
        ] {
            let bits = QrBits::encode(url).expect("fits");
            assert!(bits.version() <= 3, "{url}: version {}", bits.version());
            assert_eq!(bits.size(), 17 + 4 * u16::from(bits.version()));
            for scale in [1, 4, 5] {
                assert_eq!(decode(&bits, scale), url, "scale {scale}");
            }
        }
    }

    #[test]
    fn the_longest_address_is_version_3() {
        // 34 bytes need version 3 at level M (42 bytes), not 2 (26).
        let bits = QrBits::encode("http://255.255.255.255/u#ZZZZ-ZZZZ").expect("fits");
        assert_eq!((bits.version(), bits.size()), (3, 29));
        // With its quiet zone it is 37 modules: 5 px a module in 189 px.
        assert_eq!(bits.scale_for(189, 6), 5);
        assert_eq!(bits.side(5), 185);
        assert_eq!(bits.scale_for(36, 6), 0);
        assert_eq!(bits.scale_for(1000, 6), 6);
    }

    #[test]
    fn a_known_vector() {
        // "HELLO WORLD" at version 1: the finder patterns sit in three corners, the timing
        // pattern alternates, and the dark module is at (8, 4 * version + 9).
        let bits = QrBits::encode("HELLO WORLD").expect("fits");
        assert_eq!((bits.version(), bits.size()), (1, 21));
        let finder = |ox: u16, oy: u16| {
            for y in 0..7 {
                for x in 0..7 {
                    let ring = x == 0 || y == 0 || x == 6 || y == 6;
                    let core = (2..=4).contains(&x) && (2..=4).contains(&y);
                    assert_eq!(bits.dark(ox + x, oy + y), ring || core, "({x}, {y})");
                }
            }
        };
        finder(0, 0);
        finder(14, 0);
        finder(0, 14);
        for i in 8..13 {
            assert_eq!(bits.dark(i, 6), i % 2 == 0, "timing {i}");
            assert_eq!(bits.dark(6, i), i % 2 == 0, "timing {i}");
        }
        assert!(bits.dark(8, 13));
        assert!(!bits.dark(21, 0) && !bits.dark(0, 21) && !bits.dark(100, 100));
        assert_eq!(decode(&bits, 3), "HELLO WORLD");
    }

    #[test]
    fn too_long_is_none_and_debug_hides_the_modules() {
        let long = "x".repeat(200);
        assert!(QrBits::encode(&long).is_none());
        let bits = QrBits::encode("http://10.0.0.5/u#K7QM-2XPA").expect("fits");
        let d = format!("{bits:?}");
        assert!(d.contains("version") && !d.contains("rows"), "{d}");
    }
}
