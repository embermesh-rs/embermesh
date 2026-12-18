//! The `.emf` font format: a zero-copy reader over a byte slice.
//!
//! Layout (all integers little-endian):
//!
//! ```text
//! 0   "EMF1"
//! 4   u8  size in px          5  u8 ascent       6  u8 descent       7  u8 line height
//! 8   u16 glyph count N       10 u16 bitmap blob length
//! 12  N index entries of 10 bytes, sorted by code point:
//!       u16 code point, u16 advance (1/16 px), i8 left, i8 top, u8 w, u8 h, u16 bitmap offset
//! 12+10N  bitmap blob: per glyph h rows of ceil(w/2) bytes, high nibble = left pixel, alpha 0..=15
//! ```
//!
//! `left` is the distance from the pen to the bitmap's left edge, `top` the distance from the
//! baseline up to its top row. Every accessor is bounds-checked, so a damaged table gives missing
//! glyphs instead of a panic; [`Font::validate`] reports damage up front.

/// Magic bytes of an `.emf` file.
pub const MAGIC: &[u8; 4] = b"EMF1";
/// Size of the file header.
pub const HEADER_LEN: usize = 12;
/// Size of one index entry.
pub const ENTRY_LEN: usize = 10;

/// A parsed glyph: metrics and a borrowed alpha bitmap.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Glyph<'a> {
    /// Advance in 1/16 px.
    pub advance_q4: u16,
    /// Pen-to-bitmap distance in px.
    pub left: i8,
    /// Baseline-to-top distance in px (positive is up).
    pub top: i8,
    /// Bitmap width.
    pub w: u8,
    /// Bitmap height.
    pub h: u8,
    /// `h` rows of `(w + 1) / 2` bytes.
    pub bitmap: &'a [u8],
}

/// Why a font table is unusable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FontError {
    /// Shorter than its header or index claims.
    Truncated,
    /// Wrong magic bytes.
    BadMagic,
    /// Index not sorted by code point.
    Unsorted,
    /// A glyph's bitmap lies outside the blob.
    BitmapRange,
}

/// A font face over borrowed `.emf` bytes.
#[derive(Clone, Copy, Debug)]
pub struct Font<'a> {
    data: &'a [u8],
}

fn u16_at(d: &[u8], i: usize) -> Option<u16> {
    Some(u16::from_le_bytes([*d.get(i)?, *d.get(i + 1)?]))
}

impl<'a> Font<'a> {
    /// Wraps font bytes. Nothing is checked here; see [`Font::validate`].
    pub const fn new(data: &'a [u8]) -> Font<'a> {
        Font { data }
    }

    fn byte(&self, i: usize) -> u8 {
        self.data.get(i).copied().unwrap_or(0)
    }

    /// Nominal size in px.
    pub fn size(&self) -> u8 {
        self.byte(4)
    }

    /// Pixels above the baseline.
    pub fn ascent(&self) -> u8 {
        self.byte(5)
    }

    /// Pixels below the baseline.
    pub fn descent(&self) -> u8 {
        self.byte(6)
    }

    /// Distance between baselines.
    pub fn line_height(&self) -> u8 {
        self.byte(7)
    }

    /// Number of glyphs in the index (0 for a table that is too short).
    pub fn glyph_count(&self) -> usize {
        let n = u16_at(self.data, 8).unwrap_or(0) as usize;
        let avail = self.data.len().saturating_sub(HEADER_LEN) / ENTRY_LEN;
        n.min(avail)
    }

    fn blob(&self) -> &'a [u8] {
        let n = u16_at(self.data, 8).unwrap_or(0) as usize;
        self.data.get(HEADER_LEN + n * ENTRY_LEN..).unwrap_or(&[])
    }

    fn entry(&self, i: usize) -> Option<&'a [u8]> {
        let s = HEADER_LEN + i * ENTRY_LEN;
        self.data.get(s..s + ENTRY_LEN)
    }

    fn glyph_at(&self, i: usize) -> Option<Glyph<'a>> {
        let e = self.entry(i)?;
        let w = e[6];
        let h = e[7];
        let off = u16::from_le_bytes([e[8], e[9]]) as usize;
        let len = (w as usize).div_ceil(2) * h as usize;
        let bitmap = self.blob().get(off..off + len)?;
        Some(Glyph {
            advance_q4: u16::from_le_bytes([e[2], e[3]]),
            left: e[4] as i8,
            top: e[5] as i8,
            w,
            h,
            bitmap,
        })
    }

    /// Looks a character up. `None` means the face has no such glyph (draw a box).
    pub fn glyph(&self, c: char) -> Option<Glyph<'a>> {
        let cp = u16::try_from(c as u32).ok()?;
        let (mut lo, mut hi) = (0usize, self.glyph_count());
        while lo < hi {
            let mid = (lo + hi) / 2;
            let e = self.entry(mid)?;
            let k = u16::from_le_bytes([e[0], e[1]]);
            match k.cmp(&cp) {
                core::cmp::Ordering::Equal => return self.glyph_at(mid),
                core::cmp::Ordering::Less => lo = mid + 1,
                core::cmp::Ordering::Greater => hi = mid,
            }
        }
        None
    }

    /// Advance of `c` in 1/16 px; a missing glyph advances like the box drawn for it.
    pub fn advance_q4(&self, c: char) -> u32 {
        match self.glyph(c) {
            Some(g) => g.advance_q4 as u32,
            None => self.missing_advance_q4(),
        }
    }

    /// Advance of the box drawn for a missing glyph.
    pub fn missing_advance_q4(&self) -> u32 {
        let w = self.missing_box_width() as u32 + 2;
        w * 16
    }

    /// Width in px of the missing-glyph box.
    pub fn missing_box_width(&self) -> u16 {
        (self.size() as u16 * 5 / 9).max(3)
    }

    /// Height in px of the missing-glyph box.
    pub fn missing_box_height(&self) -> u16 {
        (self.size() as u16 * 3 / 4).max(4)
    }

    /// Checks the whole table: header, sort order and every bitmap range.
    pub fn validate(&self) -> Result<(), FontError> {
        if self.data.len() < HEADER_LEN {
            return Err(FontError::Truncated);
        }
        if &self.data[..4] != MAGIC {
            return Err(FontError::BadMagic);
        }
        let n = u16_at(self.data, 8).ok_or(FontError::Truncated)? as usize;
        let blob_len = u16_at(self.data, 10).ok_or(FontError::Truncated)? as usize;
        if self.data.len() != HEADER_LEN + n * ENTRY_LEN + blob_len {
            return Err(FontError::Truncated);
        }
        let mut prev: Option<u16> = None;
        for i in 0..n {
            let e = self.entry(i).ok_or(FontError::Truncated)?;
            let k = u16::from_le_bytes([e[0], e[1]]);
            if prev.is_some_and(|p| p >= k) {
                return Err(FontError::Unsorted);
            }
            prev = Some(k);
            if self.glyph_at(i).is_none() {
                return Err(FontError::BitmapRange);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use alloc::vec::Vec;

    use super::*;

    fn tiny() -> Vec<u8> {
        // One glyph 'A' (0x41), 3x2 bitmap, 2 bytes per row.
        let mut v = Vec::new();
        v.extend_from_slice(b"EMF1");
        v.extend_from_slice(&[10, 8, 2, 12]);
        v.extend_from_slice(&1u16.to_le_bytes());
        v.extend_from_slice(&4u16.to_le_bytes());
        v.extend_from_slice(&0x41u16.to_le_bytes());
        v.extend_from_slice(&(7u16 * 16).to_le_bytes());
        v.extend_from_slice(&[1, 8, 3, 2]);
        v.extend_from_slice(&0u16.to_le_bytes());
        v.extend_from_slice(&[0xF0, 0xF0, 0x0F, 0x00]);
        v
    }

    #[test]
    fn parses_a_tiny_font() {
        let d = tiny();
        let f = Font::new(&d);
        assert_eq!(f.validate(), Ok(()));
        assert_eq!(
            (f.size(), f.ascent(), f.descent(), f.line_height()),
            (10, 8, 2, 12)
        );
        let g = f.glyph('A').unwrap();
        assert_eq!((g.advance_q4, g.left, g.top, g.w, g.h), (112, 1, 8, 3, 2));
        assert_eq!(g.bitmap, &[0xF0, 0xF0, 0x0F, 0x00]);
        assert!(f.glyph('B').is_none());
        assert!(f.glyph('\u{10000}').is_none());
        assert_eq!(f.advance_q4('A'), 112);
        assert_eq!(f.advance_q4('B'), f.missing_advance_q4());
    }

    #[test]
    fn damaged_tables_never_panic() {
        let good = tiny();
        for cut in 0..good.len() {
            let f = Font::new(&good[..cut]);
            let _ = f.glyph('A');
            let _ = f.advance_q4('A');
            assert!(f.validate().is_err(), "cut at {cut}");
        }
        let mut bad = good.clone();
        bad[0] = b'X';
        assert_eq!(Font::new(&bad).validate(), Err(FontError::BadMagic));
        let mut bad = good.clone();
        bad[20] = 200; // bitmap offset beyond the blob
        assert!(Font::new(&bad).glyph('A').is_none());
        assert_eq!(Font::new(&bad).validate(), Err(FontError::BitmapRange));
        let empty = Font::new(&[]);
        assert_eq!(empty.glyph_count(), 0);
        assert_eq!(empty.size(), 0);
        assert!(empty.glyph('A').is_none());
    }
}
