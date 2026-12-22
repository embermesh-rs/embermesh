//! An app's picture: 320x240 RGB565 in the panel's byte order, the drawing calls on it, and the list of regions that changed since it was last sent.
//!
//! Every call clips to the picture, so no argument an app gives can reach outside it.

/// Width in pixels.
pub const W: usize = 320;
/// Height in pixels.
pub const H: usize = 240;
/// Bytes in a picture.
pub const BYTES: usize = W * H * 2;
/// The most separate regions kept; more are merged.
pub const MAX_RECTS: usize = 64;

/// A region of the picture, never empty and always inside it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Region {
    /// Left column.
    pub x: u16,
    /// Top row.
    pub y: u16,
    /// Width.
    pub w: u16,
    /// Height.
    pub h: u16,
}

impl Region {
    /// The whole picture.
    pub const FULL: Region = Region {
        x: 0,
        y: 0,
        w: W as u16,
        h: H as u16,
    };

    /// The part of a rectangle inside the picture; `None` when there is none.
    pub fn clip(x: i32, y: i32, w: i32, h: i32) -> Option<Self> {
        let (x1, y1) = (
            x.saturating_add(w).min(W as i32),
            y.saturating_add(h).min(H as i32),
        );
        let (x0, y0) = (x.max(0), y.max(0));
        (x0 < x1 && y0 < y1).then_some(Region {
            x: x0 as u16,
            y: y0 as u16,
            w: (x1 - x0) as u16,
            h: (y1 - y0) as u16,
        })
    }

    /// Pixels.
    pub fn area(&self) -> u32 {
        u32::from(self.w) * u32::from(self.h)
    }

    /// The smallest region around both.
    fn around(&self, o: &Region) -> Region {
        let (x, y) = (self.x.min(o.x), self.y.min(o.y));
        Region {
            x,
            y,
            w: (self.x + self.w).max(o.x + o.w) - x,
            h: (self.y + self.h).max(o.y + o.h) - y,
        }
    }

    /// The byte range of row `row` (counted from the region's top) in a picture.
    fn row(&self, row: usize) -> core::ops::Range<usize> {
        let start = ((usize::from(self.y) + row) * W + usize::from(self.x)) * 2;
        start..start + usize::from(self.w) * 2
    }

    /// Copies the region's pixels out of `picture` into the start of `out`, row after row. A
    /// row that does not fit is left out.
    pub fn read(&self, picture: &[u8], out: &mut [u8]) {
        let rows = out.chunks_exact_mut(usize::from(self.w) * 2);
        for (row, line) in rows.enumerate().take(usize::from(self.h)) {
            if let Some(src) = picture.get(self.row(row)) {
                line.copy_from_slice(src);
            }
        }
    }

    /// The region cut into strips of whole rows with at most `pixels` pixels each (at least one
    /// row, so `pixels` must be at least [`W`]).
    pub fn strips(self, pixels: usize) -> impl Iterator<Item = Region> {
        let rows = (pixels / usize::from(self.w).max(1)).clamp(1, H) as u16;
        (0..self.h).step_by(usize::from(rows)).map(move |r| Region {
            y: self.y + r,
            h: rows.min(self.h - r),
            ..self
        })
    }
}

/// The changed regions.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Changed {
    rects: heapless::Vec<Region, MAX_RECTS>,
}

impl Changed {
    /// None.
    pub const fn new() -> Self {
        Self {
            rects: heapless::Vec::new(),
        }
    }

    /// The regions; they may overlap.
    pub fn rects(&self) -> &[Region] {
        &self.rects
    }

    /// Forgets them.
    pub fn clear(&mut self) {
        self.rects.clear();
    }

    /// Adds a region. It is merged into one it (nearly) shares its pixels with, and, when the
    /// list is full, into the one that grows least.
    pub fn add(&mut self, r: Region) {
        let growth = |o: &Region| o.around(&r).area() - o.area();
        let best = self.rects.iter_mut().min_by_key(|o| growth(o));
        // Merging sends `growth` more pixels, a region of its own `r.area()`.
        if let Some(o) = best
            && growth(o) <= r.area()
        {
            *o = o.around(&r);
            return;
        }
        if self.rects.push(r).is_err()
            && let Some(o) = self.rects.iter_mut().min_by_key(|o| growth(o))
        {
            *o = o.around(&r);
        }
    }
}

/// Fills a rectangle; `None` when it is outside the picture.
pub fn fill(picture: &mut [u8], x: i32, y: i32, w: i32, h: i32, color: u16) -> Option<Region> {
    let r = Region::clip(x, y, w, h)?;
    let [hi, lo] = color.to_be_bytes();
    for row in 0..usize::from(r.h) {
        let line = picture.get_mut(r.row(row))?;
        if hi == lo {
            line.fill(hi);
        } else {
            for px in line.as_chunks_mut::<2>().0 {
                *px = [hi, lo];
            }
        }
    }
    Some(r)
}

/// Why a sprite was not drawn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TooShort;

/// Draws a `w`x`h` sprite (big-endian RGB565, row after row) at `x`, `y`, leaving out pixels of
/// the colour `key`. `Ok(None)` when it is outside the picture.
///
/// # Errors
///
/// [`TooShort`] when `sprite` holds fewer than `w * h` pixels.
pub fn blit(
    picture: &mut [u8],
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    sprite: &[u8],
    key: Option<u16>,
) -> Result<Option<Region>, TooShort> {
    let Some(r) = Region::clip(x, y, w, h) else {
        return Ok(None);
    };
    // A region came out, so `w` and `h` are positive and `x`, `y` at most the picture's size.
    if (sprite.len() as u64) < w as u64 * h as u64 * 2 {
        return Err(TooShort);
    }
    let stride = w as usize * 2;
    let left = (i32::from(r.x) - x) as usize * 2;
    let top = (i32::from(r.y) - y) as usize;
    let rows = sprite.chunks_exact(stride).skip(top);
    for (row, src) in rows.enumerate().take(usize::from(r.h)) {
        let src = &src[left..left + usize::from(r.w) * 2];
        let Some(line) = picture.get_mut(r.row(row)) else {
            break;
        };
        match key.map(u16::to_be_bytes) {
            None => line.copy_from_slice(src),
            Some(key) => {
                let (to, from) = (line.as_chunks_mut::<2>().0, src.as_chunks::<2>().0);
                for (d, s) in to.iter_mut().zip(from) {
                    if *s != key {
                        *d = *s;
                    }
                }
            }
        }
    }
    Ok(Some(r))
}

#[cfg(test)]
mod tests {
    use std::vec;
    use std::vec::Vec;

    use super::*;

    fn px(p: &[u8], x: usize, y: usize) -> u16 {
        let i = (y * W + x) * 2;
        u16::from_be_bytes([p[i], p[i + 1]])
    }

    #[test]
    fn clipping_takes_any_numbers() {
        assert_eq!(Region::clip(0, 0, 320, 240), Some(Region::FULL));
        assert_eq!(
            Region::clip(i32::MIN, i32::MIN, i32::MAX, i32::MAX),
            None,
            "ends left of the picture"
        );
        assert_eq!(Region::clip(-5, -5, i32::MAX, i32::MAX), Some(Region::FULL));
        for (x, y, w, h) in [(320, 0, 1, 1), (0, 240, 1, 1), (0, 0, 0, 5), (3, 3, -1, 4)] {
            assert_eq!(Region::clip(x, y, w, h), None);
        }
        let r = Region::clip(310, 230, 100, 100).expect("a corner");
        assert_eq!((r.w, r.h), (10, 10));
    }

    #[test]
    fn fill_draws_inside_only() {
        let mut p = vec![0; BYTES];
        assert!(fill(&mut p, -2, -2, 4, 4, 0x1234).is_some());
        assert_eq!((px(&p, 1, 1), px(&p, 2, 1), px(&p, 1, 2)), (0x1234, 0, 0));
        assert!(fill(&mut p, 318, 239, 9, 9, 0x5555).is_some());
        assert_eq!((px(&p, 319, 239), px(&p, 317, 239)), (0x5555, 0));
        assert_eq!(fill(&mut p, 400, 0, 5, 5, 1), None);
    }

    #[test]
    fn blit_clips_keys_and_checks_the_length() {
        let sprite: Vec<u8> = (1..=9u16).flat_map(u16::to_be_bytes).collect();
        let mut p = vec![0; BYTES];
        let r = blit(&mut p, -1, -1, 3, 3, &sprite, None).expect("long enough");
        assert_eq!(r.map(|r| (r.w, r.h)), Some((2, 2)));
        assert_eq!((px(&p, 0, 0), px(&p, 1, 1)), (5, 9));
        p.fill(0);
        assert!(blit(&mut p, 318, 238, 3, 3, &sprite, Some(2)).is_ok());
        assert_eq!((px(&p, 318, 238), px(&p, 319, 238)), (1, 0));
        assert_eq!(px(&p, 319, 239), 5);
        assert_eq!(blit(&mut p, 0, 0, 3, 3, &sprite[..17], None), Err(TooShort));
        assert_eq!(
            blit(&mut p, 0, 0, 30000, 30000, &sprite, None),
            Err(TooShort)
        );
        assert_eq!(blit(&mut p, 500, 0, 3, 3, &[], None), Ok(None));
    }

    #[test]
    fn a_moved_sprite_is_one_region() {
        let mut c = Changed::new();
        c.add(Region::clip(10, 10, 16, 16).expect("inside"));
        c.add(Region::clip(12, 11, 16, 16).expect("inside"));
        c.add(Region::clip(200, 100, 16, 16).expect("inside"));
        assert_eq!(c.rects().len(), 2);
        c.clear();
        assert!(c.rects().is_empty());
    }

    #[test]
    fn many_regions_stay_covered_and_bounded() {
        let mut c = Changed::new();
        let all: Vec<Region> = (0..300)
            .filter_map(|i| Region::clip((i * 97) % 340 - 10, (i * 61) % 250 - 5, 6, 5))
            .collect();
        all.iter().for_each(|&r| c.add(r));
        assert!(c.rects().len() <= MAX_RECTS);
        for r in all {
            assert!(c.rects().iter().any(|o| o.around(&r) == *o), "{r:?}");
        }
    }

    #[test]
    fn strips_cover_the_region_once() {
        for r in [
            Region::FULL,
            Region::clip(3, 7, 16, 16).expect("inside"),
            Region::clip(0, 0, 319, 13).expect("inside"),
        ] {
            let mut y = r.y;
            for s in r.strips(1920) {
                assert!(s.area() <= 1920 && s.x == r.x && s.w == r.w && s.y == y);
                y += s.h;
            }
            assert_eq!(y, r.y + r.h);
        }
    }

    #[test]
    fn reading_a_strip_gives_its_rows() {
        let mut p = vec![0; BYTES];
        fill(&mut p, 5, 5, 2, 2, 0xABCD);
        let r = Region::clip(4, 5, 3, 2).expect("inside");
        let mut out = [0xEE; 14];
        r.read(&p, &mut out);
        assert_eq!(
            out,
            [
                0, 0, 0xAB, 0xCD, 0xAB, 0xCD, 0, 0, 0xAB, 0xCD, 0xAB, 0xCD, 0xEE, 0xEE
            ]
        );
    }
}
