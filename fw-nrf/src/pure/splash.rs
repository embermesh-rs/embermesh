//! The boot splash layout, drawn into the frame buffer.
//!
//! - T1 (160x80 colour TFT): the 64 px flame at the left, sent to the panel by the display task
//!   after the frame buffer (see [`LOGO_AT`]); at its right the title, a rule and the node name
//!   (wrapped, as the column is 14 characters wide); the firmware version at the bottom right.
//! - T-Echo (200x200 e-paper, feature `epd`): the 128 px flame is part of the frame buffer, centred
//!   at the top; under it the title at 3x, the node name and, at the bottom right, the version.
//! - T-Echo Lite (192x176 e-paper, feature `epd-192x176`): the same, but the logo leaves only 46
//!   rows, so the title is at 2x and the version at 1x.
//!
//! The splash shows neither the role (it only runs on the companion) nor the board.

use super::font5x7::CELL_W;
use super::logo_art;
use super::mono::{FrameBuf, HEIGHT, WIDTH};
use super::theme;

/// The panel is the 1-bit e-paper (the logo is drawn in the frame buffer).
const BISTABLE: bool = cfg!(feature = "epd");

/// Where the logo's top left corner goes: centred at the top on the e-paper, at the left on the
/// TFT.
pub const LOGO_AT: (usize, usize) = if BISTABLE {
    ((WIDTH - logo_art::MONO.width as usize) / 2, 2)
} else {
    (2, 3)
};

/// The logo's size in pixels, width and height.
pub const LOGO_SIZE: (usize, usize) = if BISTABLE {
    (
        logo_art::MONO.width as usize,
        logo_art::MONO.height as usize,
    )
} else {
    (
        logo_art::COLOUR.width as usize,
        logo_art::COLOUR.height as usize,
    )
};

/// Left edge of the TFT's text column, right of the logo.
const TX: usize = 72;
/// Gap kept between text and the right/bottom edge.
const MARGIN: usize = 4;

/// The e-paper's title under the logo: its top row and its scale. The 200 row glass has room for
/// 3x.
const EPD_TITLE: (usize, usize) = if HEIGHT >= 200 { (134, 3) } else { (133, 2) };
/// Top row of the e-paper's node name.
const EPD_NAME_Y: usize = if HEIGHT >= 200 { 162 } else { 150 };
/// The version text: its top row and its scale.
const VERSION_ROW: (usize, usize) = if !BISTABLE {
    (70, 1)
} else if HEIGHT >= 200 {
    (184, 2)
} else {
    (167, 1)
};

/// Where the version text goes: its top left corner and its scale (bottom right of the screen).
pub fn version_at(version: &str) -> (usize, usize, usize) {
    let (y, scale) = VERSION_ROW;
    let w = version.chars().count() * CELL_W * scale;
    (WIDTH.saturating_sub(w + MARGIN), y, scale)
}

/// Splits `s` after at most `n` characters.
fn split_chars(s: &str, n: usize) -> (&str, &str) {
    match s.char_indices().nth(n) {
        Some((i, _)) => s.split_at(i),
        None => (s, ""),
    }
}

/// Draws the boot splash: the logo (e-paper only; the TFT's is sent to the panel after the frame
/// buffer), the title, the node name and the version.
pub fn render(fb: &mut FrameBuf, name: &str, version: &str) {
    fb.clear();
    let (vx, vy, vs) = version_at(version);
    if BISTABLE {
        let (lx, ly) = LOGO_AT;
        for (x, y, len) in logo_art::MONO.ink_spans() {
            fb.fill_rect(lx + x, ly + y, len, 1, true);
        }
        let title = "EmberMesh";
        let (ty, ts) = EPD_TITLE;
        fb.text(
            WIDTH.saturating_sub(title.chars().count() * CELL_W * ts) / 2,
            ty,
            title,
            ts,
        );
        // "Name: " and the name at 2x when they fit, else at 1x (clipped at the edge).
        let line_chars = 6 + name.chars().count();
        let ns = if line_chars * CELL_W * 2 <= WIDTH - 2 * MARGIN {
            2
        } else {
            1
        };
        fb.text(MARGIN, EPD_NAME_Y, "Name: ", ns);
        fb.text(MARGIN + 6 * CELL_W * ns, EPD_NAME_Y, name, ns);
        fb.text(vx, vy, version, vs);
        return;
    }
    fb.pen(theme::INFO);
    fb.text(TX, 6, "EmberMesh", 1);
    fb.pen(theme::FAINT);
    fb.fill_rect(TX, 16, WIDTH - TX - MARGIN, 1, true);
    fb.pen(theme::DIM);
    fb.text(TX, 22, "Name:", 1);
    fb.pen(theme::WHITE);
    let per_line = (WIDTH - TX - MARGIN) / CELL_W;
    let mut rest = name;
    // Three lines at most; the rest of a very long name is cut.
    for line in 0..3 {
        let (head, tail) = split_chars(rest, per_line);
        fb.text(TX, 32 + 10 * line, head, 1);
        rest = tail;
    }
    fb.pen(theme::DIM);
    fb.text(vx, vy, version, vs);
}

#[cfg(test)]
mod tests {
    extern crate std;

    use std::string::String;
    use std::vec::Vec;

    use super::super::mono::expand_row_attr;
    use super::*;

    /// The bounding box (x0, y0, x1, y1 exclusive) of lit pixels in the rectangle, if any.
    fn bbox(
        fb: &FrameBuf,
        x0: usize,
        y0: usize,
        x1: usize,
        y1: usize,
    ) -> Option<(usize, usize, usize, usize)> {
        let mut b: Option<(usize, usize, usize, usize)> = None;
        for y in y0..y1.min(HEIGHT) {
            for x in x0..x1.min(WIDTH) {
                if fb.pixel(x, y) {
                    b = Some(match b {
                        None => (x, y, x + 1, y + 1),
                        Some((a, c, d, e)) => (a.min(x), c.min(y), d.max(x + 1), e.max(y + 1)),
                    });
                }
            }
        }
        b
    }

    fn lit(fb: &FrameBuf) -> usize {
        (0..HEIGHT)
            .map(|y| (0..WIDTH).filter(|&x| fb.pixel(x, y)).count())
            .sum()
    }

    fn drawn(name: &str) -> FrameBuf {
        let mut fb = FrameBuf::new();
        render(&mut fb, name, "v1.19.0.1");
        fb
    }

    /// A frame buffer with only `text` drawn at `(x, y)`, to compare against.
    fn only_text(x: usize, y: usize, text: &str, scale: usize) -> FrameBuf {
        let mut fb = FrameBuf::new();
        fb.clear();
        fb.text(x, y, text, scale);
        fb
    }

    #[test]
    fn version_sits_in_the_bottom_right() {
        let fb = drawn("Ember");
        let (vx, vy, vs) = version_at("v1.19.0.1");
        let w = 9 * CELL_W * vs;
        // The right edge is within the margin, the text is in the bottom fifth.
        assert!(vx + w <= WIDTH && WIDTH - (vx + w) <= MARGIN);
        assert!(vy >= HEIGHT * 4 / 5 - 10 && vy + 8 * vs <= HEIGHT);
        // Everything drawn in that rectangle is exactly the version text.
        let expect = only_text(vx, vy, "v1.19.0.1", vs);
        let want = bbox(&expect, 0, 0, WIDTH, HEIGHT).expect("version has ink");
        let got = bbox(&fb, vx.saturating_sub(2), vy, WIDTH, HEIGHT).expect("version drawn");
        assert_eq!(got, want);
        for y in vy..HEIGHT {
            for x in vx..vx + w {
                assert_eq!(fb.pixel(x, y), expect.pixel(x, y), "({x},{y})");
            }
        }
    }

    /// The version of a release candidate is on the screen from its first character to its last.
    #[test]
    fn the_longest_version_fits() {
        for version in ["v1.19.0.1-rc.8", "v1.19.0.1-rc.99"] {
            let (vx, vy, vs) = version_at(version);
            let w = version.len() * CELL_W * vs;
            assert!(vx > 0 && vx + w + MARGIN == WIDTH, "{version}: {vx}");
            let mut fb = FrameBuf::new();
            render(&mut fb, "Ember", version);
            let expect = only_text(vx, vy, version, vs);
            for y in vy..HEIGHT {
                for x in 0..WIDTH {
                    assert_eq!(fb.pixel(x, y), expect.pixel(x, y), "{version} ({x},{y})");
                }
            }
        }
    }

    #[test]
    fn role_and_board_strings_are_gone() {
        // Draw each forbidden string where the old layout put it and check none of them is there.
        let fb = drawn("Ember");
        let old: &[(usize, usize, &str, usize)] = if BISTABLE {
            &[
                (6, HEIGHT - 44, "Role: ", 2),
                (6 + 72, HEIGHT - 44, "Companion", 2),
                (6, HEIGHT - 10, "LilyGo T-Echo", 1),
            ]
        } else {
            &[
                (TX, 38, "Role: ", 1),
                (TX + 36, 38, "Companion", 1),
                (2, 68, "Heltec Mesh Node T1", 1),
            ]
        };
        for &(x, y, s, sc) in old {
            let probe = only_text(x, y, s, sc);
            let b = bbox(&probe, 0, 0, WIDTH, HEIGHT).expect("probe has ink");
            let hits = (b.1..b.3)
                .flat_map(|yy| (b.0..b.2).map(move |xx| (xx, yy)))
                .filter(|&(xx, yy)| probe.pixel(xx, yy) && fb.pixel(xx, yy))
                .count();
            let total = (b.1..b.3)
                .flat_map(|yy| (b.0..b.2).map(move |xx| (xx, yy)))
                .filter(|&(xx, yy)| probe.pixel(xx, yy))
                .count();
            assert!(hits * 2 < total, "{s:?} still drawn ({hits}/{total})");
        }
    }

    #[test]
    fn e_paper_splash_lines_do_not_touch() {
        if !BISTABLE {
            return;
        }
        let (ty, ts) = EPD_TITLE;
        let (vy, vs) = VERSION_ROW;
        // Glyphs are 7 rows high (8 with a descender). The name is at most 2x.
        assert!(LOGO_AT.1 + LOGO_SIZE.1 < ty);
        assert!(ty + 8 * ts <= EPD_NAME_Y);
        assert!(EPD_NAME_Y + 8 * 2 <= vy);
        assert!(vy + 8 * vs <= HEIGHT);
        // And in the picture: a blank row above each line, with letters that reach down.
        let fb = drawn("gjpqy");
        for y in [ty - 1, EPD_NAME_Y - 1, vy - 1] {
            assert!(bbox(&fb, 0, y, WIDTH, y + 1).is_none(), "row {y}");
        }
    }

    #[test]
    fn splash_text_and_name_are_drawn() {
        let a = drawn("Ember");
        let b = drawn("Different");
        assert_ne!(a, b, "the node name shows");
        assert!(lit(&a) > 100);
    }

    #[test]
    fn logo_fits_and_is_larger_than_before() {
        let (lx, ly) = LOGO_AT;
        let (w, h) = LOGO_SIZE;
        assert!(lx + w <= WIDTH && ly + h <= HEIGHT);
        if BISTABLE {
            assert!(h >= 128 && lx * 2 + w == WIDTH);
            // The ink of the logo is in the frame buffer, inside its box.
            let fb = drawn("Ember");
            let b = bbox(&fb, 0, 0, WIDTH, ly + h).expect("logo ink");
            assert!(b.0 >= lx && b.2 <= lx + w && b.1 >= ly && b.3 <= ly + h);
        } else {
            assert!((64..=HEIGHT).contains(&h));
            // The TFT's logo is sent separately: the text column starts right of it, and the
            // logo does not reach the version row.
            assert!(lx + w < TX);
            assert!(ly + h <= version_at("v1.19.0.1").1);
        }
    }

    #[test]
    fn long_and_odd_names_stay_on_screen() {
        let long: String = core::iter::repeat_n('W', 31).collect();
        for name in [long.as_str(), "", "Ünï€", "x"] {
            let fb = drawn(name);
            assert!(lit(&fb) > 0);
        }
        // On the TFT nothing but the logo (sent separately) may sit left of the text column.
        if !BISTABLE {
            let fb = drawn(&long);
            assert!(bbox(&fb, 0, 0, TX - 1, HEIGHT).is_none());
        }
    }

    #[test]
    fn split_chars_cuts_on_character_boundaries() {
        assert_eq!(split_chars("abcdef", 4), ("abcd", "ef"));
        assert_eq!(split_chars("abc", 4), ("abc", ""));
        assert_eq!(split_chars("aé€z", 2), ("aé", "€z"));
        assert_eq!(split_chars("", 3), ("", ""));
        assert_eq!(split_chars("abc", 0), ("", "abc"));
    }

    /// Writes PNG previews when `SPLASH_PREVIEW_DIR` names a directory (not part of the checks).
    #[test]
    fn write_preview_png() {
        let Some(dir) = std::env::var_os("SPLASH_PREVIEW_DIR") else {
            return;
        };
        let fb = drawn("EmberMesh-Node-01");
        let mut rgb: Vec<u8> = Vec::new();
        let mut line = std::vec![0u8; WIDTH * 2];
        for y in 0..HEIGHT {
            if BISTABLE {
                for x in 0..WIDTH {
                    let v = if fb.pixel(x, y) { 0u8 } else { 255 };
                    rgb.extend_from_slice(&[v, v, v]);
                }
            } else {
                let attrs = fb.attr_row(y).expect("attrs");
                expand_row_attr(fb.row(y).expect("row"), attrs, &theme::PALETTE, &mut line);
                for x in 0..WIDTH {
                    let p = u16::from_be_bytes([line[2 * x], line[2 * x + 1]]);
                    rgb.extend_from_slice(&unpack565(p));
                }
            }
        }
        if !BISTABLE {
            // Overlay the logo as the panel receives it.
            let logo = logo_art::COLOUR;
            let mut rows = logo.rows();
            let mut l = std::vec![0u8; usize::from(logo.width) * 2];
            let (lx, ly) = LOGO_AT;
            let mut y = 0;
            while rows.next_row(&mut l) {
                for x in 0..usize::from(logo.width) {
                    let p = u16::from_be_bytes([l[2 * x], l[2 * x + 1]]);
                    let o = ((ly + y) * WIDTH + lx + x) * 3;
                    rgb[o..o + 3].copy_from_slice(&unpack565(p));
                }
                y += 1;
            }
        }
        let name = match (BISTABLE, HEIGHT) {
            (false, _) => "t1.png",
            (true, 200) => "techo.png",
            (true, _) => "techo-lite.png",
        };
        let path = std::path::Path::new(&dir).join(name);
        std::fs::write(path, png(WIDTH, HEIGHT, &rgb)).expect("write preview");
    }

    fn unpack565(p: u16) -> [u8; 3] {
        let (r, g, b) = (
            u32::from(p >> 11),
            u32::from(p >> 5 & 63),
            u32::from(p & 31),
        );
        [
            (r * 255 / 31) as u8,
            (g * 255 / 63) as u8,
            (b * 255 / 31) as u8,
        ]
    }

    /// A minimal 8-bit RGB PNG (stored deflate blocks), enlarged 4x for viewing.
    fn png(w: usize, h: usize, rgb: &[u8]) -> Vec<u8> {
        const K: usize = 4;
        let mut raw = Vec::new();
        for y in 0..h * K {
            raw.push(0);
            for x in 0..w * K {
                let o = ((y / K) * w + x / K) * 3;
                raw.extend_from_slice(&rgb[o..o + 3]);
            }
        }
        let mut z = std::vec![0x78, 0x01];
        let mut chunks = raw.chunks(65535).peekable();
        while let Some(c) = chunks.next() {
            z.push(u8::from(chunks.peek().is_none()));
            z.extend_from_slice(&(c.len() as u16).to_le_bytes());
            z.extend_from_slice(&(!(c.len() as u16)).to_le_bytes());
            z.extend_from_slice(c);
        }
        let (mut a, mut b) = (1u32, 0u32);
        for &v in &raw {
            a = (a + u32::from(v)) % 65521;
            b = (b + a) % 65521;
        }
        z.extend_from_slice(&(b << 16 | a).to_be_bytes());
        let mut out = std::vec![0x89, b'P', b'N', b'G', 13, 10, 26, 10];
        let mut hdr = Vec::new();
        hdr.extend_from_slice(&((w * K) as u32).to_be_bytes());
        hdr.extend_from_slice(&((h * K) as u32).to_be_bytes());
        hdr.extend_from_slice(&[8, 2, 0, 0, 0]);
        chunk(&mut out, b"IHDR", &hdr);
        chunk(&mut out, b"IDAT", &z);
        chunk(&mut out, b"IEND", &[]);
        out
    }

    fn chunk(out: &mut Vec<u8>, kind: &[u8; 4], body: &[u8]) {
        out.extend_from_slice(&(body.len() as u32).to_be_bytes());
        let start = out.len();
        out.extend_from_slice(kind);
        out.extend_from_slice(body);
        let mut crc = !0u32;
        for &b in &out[start..] {
            crc ^= u32::from(b);
            for _ in 0..8 {
                crc = if crc & 1 != 0 {
                    crc >> 1 ^ 0xEDB8_8320
                } else {
                    crc >> 1
                };
            }
        }
        out.extend_from_slice(&(!crc).to_be_bytes());
    }
}
