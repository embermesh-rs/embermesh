//! Cells: the unit of retained painting.
//!
//! Every screen describes itself as an ordered list of cells (back to front). A cell is a
//! rectangle, a hash of everything that decides how it looks, and a closure that draws it. The
//! same description runs in two modes:
//!
//! * `Collect` records `(rect, hash)` only. The UI diffs the list against the previous one, and
//!   every cell that appeared, vanished or changed hash becomes a dirty rectangle. That is what
//!   keeps dirty regions minimal and idle free of redraws.
//! * `Draw` runs the closures of the cells that intersect the canvas, clipped to the cell's rectangle.
//!
//! Because a repaint of a dirty rectangle redraws every cell that intersects it, back to front,
//! the result is the same whether the screen is drawn in one piece or in strips.

use alloc::vec::Vec;

use crate::canvas::Canvas;
use crate::geom::Rect;

/// FNV-1a hasher for cell contents.
#[derive(Clone, Copy, Debug)]
pub struct Fnv(u32);

impl Default for Fnv {
    fn default() -> Self {
        Fnv(0x811C_9DC5)
    }
}

impl Fnv {
    /// Adds raw bytes. Kept out of line: the many small hash closures call it, and inlined it
    /// would unroll the loop in each of them.
    #[inline(never)]
    pub fn bytes(&mut self, b: &[u8]) -> &mut Self {
        for &x in b {
            self.0 = (self.0 ^ x as u32).wrapping_mul(0x0100_0193);
        }
        self
    }

    /// Adds one byte.
    pub fn u8(&mut self, v: u8) -> &mut Self {
        self.bytes(&[v])
    }

    /// Adds a `u16`.
    pub fn u16(&mut self, v: u16) -> &mut Self {
        self.bytes(&v.to_le_bytes())
    }

    /// Adds a `u32`.
    pub fn u32(&mut self, v: u32) -> &mut Self {
        self.bytes(&v.to_le_bytes())
    }

    /// Adds an `i32`.
    pub fn i32(&mut self, v: i32) -> &mut Self {
        self.bytes(&v.to_le_bytes())
    }

    /// Adds a `usize` (as `u32`).
    pub fn usize(&mut self, v: usize) -> &mut Self {
        self.u32(v as u32)
    }

    /// Adds a bool.
    pub fn bool(&mut self, v: bool) -> &mut Self {
        self.u8(v as u8)
    }

    /// Adds a string with its length, so adjacent strings cannot run together.
    pub fn str(&mut self, s: &str) -> &mut Self {
        self.u32(s.len() as u32).bytes(s.as_bytes())
    }

    /// The hash so far.
    pub fn finish(&self) -> u32 {
        self.0
    }
}

/// A recorded cell: where it is and what it looked like.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cell {
    /// Cell rectangle.
    pub rect: Rect,
    /// Hash of the cell's visible state.
    pub hash: u32,
}

/// The two modes of a painting pass.
pub enum Paint<'a, 'b> {
    /// Record cells.
    Collect(&'a mut Vec<Cell>),
    /// Draw cells onto a canvas.
    Draw(&'a mut Canvas<'b>),
}

impl Paint<'_, '_> {
    /// Declares one cell. `hash` feeds everything the drawing depends on; `draw` paints it.
    /// Only the closure for the active mode runs.
    pub fn cell(
        &mut self,
        rect: Rect,
        hash: impl FnOnce(&mut Fnv),
        draw: impl FnOnce(&mut Canvas<'_>),
    ) {
        // Each call site gets only this thin wrapper; the work is in the one shared body.
        let (mut hash, mut draw) = (Some(hash), Some(draw));
        self.cell_dyn(
            rect,
            &mut |h| {
                if let Some(f) = hash.take() {
                    f(h);
                }
            },
            &mut |c| {
                if let Some(f) = draw.take() {
                    f(c);
                }
            },
        );
    }

    #[inline(never)]
    fn cell_dyn(
        &mut self,
        rect: Rect,
        hash: &mut dyn FnMut(&mut Fnv),
        draw: &mut dyn FnMut(&mut Canvas<'_>),
    ) {
        if rect.is_empty() {
            return;
        }
        match self {
            Paint::Collect(v) => {
                let mut h = Fnv::default();
                hash(&mut h);
                v.push(Cell {
                    rect,
                    hash: h.finish(),
                });
            }
            Paint::Draw(c) => {
                if rect.intersect(&c.area()).is_none() {
                    return;
                }
                let old = c.set_clip(rect);
                draw(c);
                c.restore_clip(old);
            }
        }
    }
}

/// Adds to `dirty` the rectangle of every cell in `new` that has no identical twin in `old`,
/// and of every cell in `old` that has none in `new`.
///
/// Cells are matched as a set (rectangle and hash, one to one), not by position in the list. So
/// two overlapping cells that swap z-order with unchanged hashes are not repainted; a cell must
/// change its hash or rectangle to be redrawn.
pub fn diff(old: &[Cell], new: &[Cell], dirty: &mut crate::dirty::DirtyList) {
    let mut taken: Vec<bool> = alloc::vec![false; old.len()];
    for n in new {
        match old
            .iter()
            .enumerate()
            .position(|(i, o)| !taken[i] && o == n)
        {
            Some(i) => taken[i] = true,
            None => dirty.add(n.rect),
        }
    }
    for (o, t) in old.iter().zip(taken) {
        if !t {
            dirty.add(o.rect);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dirty::DirtyList;

    fn cell(x: u16, h: u32) -> Cell {
        Cell {
            rect: Rect::new(x, 0, 10, 10),
            hash: h,
        }
    }

    #[test]
    fn diff_reports_only_changes() {
        let a = [cell(0, 1), cell(100, 2), cell(200, 3)];
        let mut d = DirtyList::new();
        diff(&a, &a, &mut d);
        assert!(d.is_empty());
        let b = [cell(0, 1), cell(100, 9), cell(200, 3)];
        diff(&a, &b, &mut d);
        assert_eq!(d.rects(), &[Rect::new(100, 0, 10, 10)]);
        let mut d = DirtyList::new();
        diff(&a, &a[..2], &mut d);
        assert_eq!(d.rects(), &[Rect::new(200, 0, 10, 10)]);
        let mut d = DirtyList::new();
        diff(&[], &a[..1], &mut d);
        assert_eq!(d.rects().len(), 1);
    }

    #[test]
    fn duplicates_match_one_to_one() {
        let a = [cell(0, 1), cell(0, 1)];
        let mut d = DirtyList::new();
        diff(&a, &a[..1], &mut d);
        assert_eq!(d.rects().len(), 1, "the second twin vanished");
    }

    #[test]
    fn fnv_separates_strings() {
        let mut a = Fnv::default();
        a.str("ab").str("c");
        let mut b = Fnv::default();
        b.str("a").str("bc");
        assert_ne!(a.finish(), b.finish());
    }
}
