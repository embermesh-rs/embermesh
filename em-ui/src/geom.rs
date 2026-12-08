//! Screen geometry: the panel size and an integer rectangle.

/// Panel width in pixels (landscape).
pub const WIDTH: u16 = 320;
/// Panel height in pixels (landscape).
pub const HEIGHT: u16 = 240;

/// An axis-aligned rectangle in screen coordinates (origin top left).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Rect {
    /// Left edge.
    pub x: u16,
    /// Top edge.
    pub y: u16,
    /// Width in pixels.
    pub w: u16,
    /// Height in pixels.
    pub h: u16,
}

impl Rect {
    /// The whole panel.
    pub const SCREEN: Rect = Rect {
        x: 0,
        y: 0,
        w: WIDTH,
        h: HEIGHT,
    };

    /// Builds a rectangle.
    pub const fn new(x: u16, y: u16, w: u16, h: u16) -> Rect {
        Rect { x, y, w, h }
    }

    /// One past the right edge (exclusive), widened so it cannot overflow.
    pub const fn right(&self) -> u32 {
        self.x as u32 + self.w as u32
    }

    /// One past the bottom edge (exclusive), widened so it cannot overflow.
    pub const fn bottom(&self) -> u32 {
        self.y as u32 + self.h as u32
    }

    /// The overlap of two rectangles, or [`None`] when they share no pixel.
    pub fn intersect(&self, o: &Rect) -> Option<Rect> {
        let x0 = self.x.max(o.x);
        let y0 = self.y.max(o.y);
        let x1 = self.right().min(o.right());
        let y1 = self.bottom().min(o.bottom());
        if x1 <= x0 as u32 || y1 <= y0 as u32 {
            return None;
        }
        Some(Rect {
            x: x0,
            y: y0,
            w: (x1 - x0 as u32) as u16,
            h: (y1 - y0 as u32) as u16,
        })
    }

    /// The bounding box of two rectangles. An empty rectangle contributes nothing.
    pub fn union(&self, o: &Rect) -> Rect {
        if self.is_empty() {
            return *o;
        }
        if o.is_empty() {
            return *self;
        }
        let x0 = self.x.min(o.x);
        let y0 = self.y.min(o.y);
        let x1 = self.right().max(o.right());
        let y1 = self.bottom().max(o.bottom());
        Rect {
            x: x0,
            y: y0,
            w: (x1 - x0 as u32).min(u16::MAX as u32) as u16,
            h: (y1 - y0 as u32).min(u16::MAX as u32) as u16,
        }
    }

    /// Number of pixels.
    pub fn area(&self) -> u32 {
        self.w as u32 * self.h as u32
    }

    /// True when the rectangle holds no pixel.
    pub fn is_empty(&self) -> bool {
        self.w == 0 || self.h == 0
    }

    /// True when the pixel (`x`, `y`) lies inside.
    pub fn contains(&self, x: i32, y: i32) -> bool {
        x >= self.x as i32
            && y >= self.y as i32
            && x < self.right() as i32
            && y < self.bottom() as i32
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn intersect_and_union() {
        let a = Rect::new(10, 10, 20, 20);
        let b = Rect::new(20, 25, 20, 20);
        assert_eq!(a.intersect(&b), Some(Rect::new(20, 25, 10, 5)));
        assert_eq!(a.union(&b), Rect::new(10, 10, 30, 35));
        assert_eq!(
            a.intersect(&Rect::new(30, 10, 5, 5)),
            None,
            "touching is not overlapping"
        );
        assert_eq!(a.intersect(&Rect::new(0, 0, 0, 50)), None);
    }

    #[test]
    fn empty_rects() {
        let e = Rect::new(5, 5, 0, 9);
        let a = Rect::new(1, 2, 3, 4);
        assert!(e.is_empty());
        assert_eq!(e.union(&a), a);
        assert_eq!(a.union(&e), a);
        assert_eq!(e.area(), 0);
        assert_eq!(Rect::SCREEN.area(), 320 * 240);
    }

    #[test]
    fn no_overflow_at_the_limit() {
        let a = Rect::new(u16::MAX, u16::MAX, u16::MAX, u16::MAX);
        let b = Rect::new(0, 0, u16::MAX, u16::MAX);
        assert_eq!(a.intersect(&b), None);
        let u = a.union(&b);
        assert_eq!((u.x, u.y, u.w, u.h), (0, 0, u16::MAX, u16::MAX));
        assert!(a.area() > 0);
    }
}
