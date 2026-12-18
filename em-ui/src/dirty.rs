//! Dirty rectangles and the strip planner that turns them into DMA-sized pieces.

use heapless::Vec;

use crate::geom::Rect;

/// Most rectangles a [`DirtyList`] keeps.
pub const MAX_DIRTY: usize = 16;

/// Two rectangles merge when their union adds fewer than this many pixels beyond both.
const MERGE_SLACK: i64 = 1024;

/// A short list of screen rectangles that need repainting.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DirtyList {
    v: Vec<Rect, MAX_DIRTY>,
}

/// Pixels the union of `a` and `b` covers beyond the two rectangles' own area (negative when
/// they overlap a lot).
fn growth(a: &Rect, b: &Rect) -> i64 {
    a.union(b).area() as i64 - a.area() as i64 - b.area() as i64
}

fn overlaps(a: &Rect, b: &Rect) -> bool {
    a.intersect(b).is_some()
}

impl DirtyList {
    /// An empty list.
    pub const fn new() -> Self {
        DirtyList { v: Vec::new() }
    }

    /// A list holding just the whole screen.
    pub fn full() -> Self {
        let mut l = Self::new();
        l.add(Rect::SCREEN);
        l
    }

    /// Adds a rectangle (clipped to the screen; empty ones are ignored).
    ///
    /// It merges with every rectangle it overlaps or whose union adds fewer than 1024 pixels.
    /// When the list is full, the pair with the smallest growth is merged to make room.
    pub fn add(&mut self, r: Rect) {
        let Some(mut cur) = r.intersect(&Rect::SCREEN) else {
            return;
        };
        loop {
            // Absorb every rectangle that should merge with `cur`, until nothing changes.
            let mut changed = true;
            while changed {
                changed = false;
                let mut i = 0;
                while i < self.v.len() {
                    let o = self.v[i];
                    if overlaps(&o, &cur) || growth(&o, &cur) < MERGE_SLACK {
                        cur = cur.union(&o);
                        self.v.remove(i);
                        changed = true;
                    } else {
                        i += 1;
                    }
                }
            }
            if self.v.len() < MAX_DIRTY {
                // Cannot fail: there is room.
                let _ = self.v.push(cur);
                return;
            }
            // Full: merge the cheapest pair among the stored rectangles and `cur`.
            let n = self.v.len();
            let mut best: Option<(usize, usize, i64)> = None;
            for i in 0..=n {
                for j in (i + 1)..=n {
                    let a = if i == n { cur } else { self.v[i] };
                    let b = if j == n { cur } else { self.v[j] };
                    let g = growth(&a, &b);
                    if best.is_none_or(|(_, _, bg)| g < bg) {
                        best = Some((i, j, g));
                    }
                }
            }
            let Some((i, j, _)) = best else {
                return;
            };
            if j == n {
                cur = cur.union(&self.v[i]);
                self.v.remove(i);
            } else {
                let merged = self.v[i].union(&self.v[j]);
                self.v[i] = merged;
                self.v.remove(j);
            }
        }
    }

    /// The rectangles, in insertion order.
    pub fn rects(&self) -> &[Rect] {
        &self.v
    }

    /// True when nothing needs repainting.
    pub fn is_empty(&self) -> bool {
        self.v.is_empty()
    }

    /// Empties the list.
    pub fn clear(&mut self) {
        self.v.clear();
    }

    /// Total pixels covered by the rectangles (they are disjoint or merged, so this may count a
    /// few overlapping pixels twice).
    pub fn pixels(&self) -> u32 {
        self.v.iter().map(Rect::area).sum()
    }
}

/// Strips of the merged rectangles: each the full width of its rectangle and
/// `max(1, max_pixels / w)` rows.
#[derive(Clone, Debug)]
pub struct StripPlan {
    rects: Vec<Rect, MAX_DIRTY>,
    max_pixels: usize,
    idx: usize,
    next_y: u16,
}

impl StripPlan {
    /// Plans strips of at most `max_pixels` pixels (a rectangle wider than that gets one-row strips).
    pub fn new(d: &DirtyList, max_pixels: usize) -> Self {
        let rects = d.v.clone();
        let next_y = rects.first().map_or(0, |r| r.y);
        StripPlan {
            rects,
            max_pixels,
            idx: 0,
            next_y,
        }
    }
}

impl Iterator for StripPlan {
    type Item = Rect;

    fn next(&mut self) -> Option<Rect> {
        loop {
            let r = *self.rects.get(self.idx)?;
            let bottom = r.bottom();
            if r.is_empty() || self.next_y as u32 >= bottom {
                self.idx += 1;
                if let Some(n) = self.rects.get(self.idx) {
                    self.next_y = n.y;
                }
                continue;
            }
            let rows = (self.max_pixels / r.w as usize).max(1) as u32;
            let h = rows.min(bottom - self.next_y as u32) as u16;
            let strip = Rect::new(r.x, self.next_y, r.w, h);
            self.next_y += h;
            return Some(strip);
        }
    }
}

#[cfg(test)]
mod tests {
    use alloc::vec::Vec;

    use super::*;

    #[test]
    fn empty_and_off_screen_are_ignored() {
        let mut d = DirtyList::new();
        d.add(Rect::new(10, 10, 0, 5));
        d.add(Rect::new(400, 10, 5, 5));
        assert!(d.is_empty());
        d.add(Rect::new(310, 230, 50, 50));
        assert_eq!(d.rects(), &[Rect::new(310, 230, 10, 10)]);
    }

    #[test]
    fn overlapping_rects_merge() {
        let mut d = DirtyList::new();
        d.add(Rect::new(0, 0, 100, 100));
        d.add(Rect::new(50, 50, 100, 100));
        assert_eq!(d.rects(), &[Rect::new(0, 0, 150, 150)]);
    }

    #[test]
    fn near_rects_merge_far_rects_do_not() {
        let mut d = DirtyList::new();
        d.add(Rect::new(0, 0, 40, 16));
        d.add(Rect::new(0, 16, 40, 16)); // adjacent, no growth
        assert_eq!(d.rects().len(), 1);
        d.add(Rect::new(200, 200, 10, 10));
        assert_eq!(d.rects().len(), 2);
        // Union would add >= 1024 pixels: stays separate.
        let mut d = DirtyList::new();
        d.add(Rect::new(0, 0, 32, 32));
        d.add(Rect::new(100, 0, 32, 32));
        assert_eq!(d.rects().len(), 2);
    }

    #[test]
    fn merge_cascades() {
        let mut d = DirtyList::new();
        d.add(Rect::new(0, 0, 10, 10));
        d.add(Rect::new(100, 100, 10, 10));
        // Bridges both: everything collapses.
        d.add(Rect::new(5, 5, 100, 100));
        assert_eq!(d.rects().len(), 1);
    }

    #[test]
    fn full_list_stays_bounded_and_covers_everything() {
        let mut d = DirtyList::new();
        let mut added = Vec::new();
        for i in 0..40u16 {
            let r = Rect::new((i * 37) % 280, (i * 53) % 200, 20, 20);
            added.push(r);
            d.add(r);
            assert!(d.rects().len() <= MAX_DIRTY);
        }
        for r in added {
            assert!(
                d.rects().iter().any(|m| m.union(&r) == *m),
                "{r:?} lost from {:?}",
                d.rects()
            );
        }
    }

    #[test]
    fn full_is_the_screen() {
        assert_eq!(DirtyList::full().rects(), &[Rect::SCREEN]);
    }

    #[test]
    fn strips_cover_each_rect_exactly() {
        let mut d = DirtyList::new();
        d.add(Rect::new(0, 0, 320, 240));
        let strips: Vec<Rect> = StripPlan::new(&d, 3840).collect();
        assert_eq!(strips.len(), 20);
        assert!(strips.iter().all(|s| s.w == 320 && s.h == 12));
        assert_eq!(strips.iter().map(Rect::area).sum::<u32>(), 320 * 240);
        assert_eq!(strips[1].y, 12);

        // Uneven: last strip shorter.
        let mut d = DirtyList::new();
        d.add(Rect::new(8, 10, 100, 45));
        let strips: Vec<Rect> = StripPlan::new(&d, 3840).collect();
        assert_eq!(
            strips,
            [Rect::new(8, 10, 100, 38), Rect::new(8, 48, 100, 7)]
        );
    }

    #[test]
    fn strips_degenerate_inputs() {
        assert_eq!(StripPlan::new(&DirtyList::new(), 3840).count(), 0);
        let d = DirtyList::full();
        // max_pixels smaller than a row: one row per strip.
        assert_eq!(StripPlan::new(&d, 1).count(), 240);
        assert_eq!(StripPlan::new(&d, 0).count(), 240);
        let mut d = DirtyList::new();
        d.add(Rect::new(0, 0, 10, 10));
        d.add(Rect::new(300, 200, 10, 10));
        assert_eq!(StripPlan::new(&d, 1_000_000).count(), 2);
    }
}
