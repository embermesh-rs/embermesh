//! The allocator inside an app's fixed memory block: everything a script allocates comes from the
//! block, an allocation that does not fit returns `None` (Lua then collects and retries, or raises
//! its memory error), and the block is given back as a whole when the app ends or is stopped.
//!
//! The block is an array of 8-byte cells. Every chunk has one header cell in front (its size and
//! use, and where the chunk before it starts), so a chunk's payload is 8-byte aligned. Free
//! chunks are kept in lists by size with a bitmap over the lists: finding one takes constant time
//! in the usual case, and freeing merges with free neighbours.
//!
//! The memory is reached through [`Cells`], so this file needs no `unsafe` and the host tests run
//! it on a plain vector. The C code of the interpreter writes to the same block. Should a fault
//! there ever overwrite a header, the heap must not follow it out of the block: every index and
//! size read from the block is checked, in release builds too, and what does not fit is
//! [`Damaged`], which ends the app.

/// Bytes in a cell.
pub const CELL: usize = 8;

/// The block does not hold what the allocator wrote there: the app must end.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Damaged;

/// The memory under a [`Heap`]: 8-byte cells by index. An index past the end is [`Damaged`].
pub trait Cells {
    /// Number of cells.
    fn len(&self) -> usize;
    /// Whether there are none.
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
    /// Reads cell `i`.
    ///
    /// # Errors
    ///
    /// [`Damaged`] when there is no such cell.
    fn get(&self, i: usize) -> Result<u64, Damaged>;
    /// Writes cell `i`.
    ///
    /// # Errors
    ///
    /// [`Damaged`] when there is no such cell.
    fn set(&mut self, i: usize, v: u64) -> Result<(), Damaged>;
    /// Copies `n` cells from `from` to `to`.
    ///
    /// # Errors
    ///
    /// [`Damaged`] when one of the ranges leaves the block, or they overlap.
    fn copy(&mut self, from: usize, to: usize, n: usize) -> Result<(), Damaged>;
}

/// Lists for the exact sizes `1..EXACT` cells (0 is unused).
const EXACT: usize = 32;
/// Lists for larger sizes: four per power of two, from 32 cells up to 2^24.
const BINS: usize = EXACT + 4 * 19;
/// The largest block, in cells.
const MAX_CELLS: usize = 1 << 24;
/// "No chunk" in the links.
const NONE: u32 = u32::MAX;

/// A chunk's header: payload cells, used or free, and the header index of the chunk before it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Header {
    size: u32,
    used: bool,
    prev: u32,
}

impl Header {
    fn unpack(v: u64) -> Self {
        let low = v as u32;
        Self {
            size: low >> 1,
            used: low & 1 != 0,
            prev: (v >> 32) as u32,
        }
    }

    fn pack(self) -> u64 {
        u64::from(self.prev) << 32 | u64::from(self.size << 1 | u32::from(self.used))
    }
}

/// The list a free chunk of `size` cells belongs to.
fn bin_of(size: u32) -> usize {
    let s = size as usize;
    if s < EXACT {
        return s;
    }
    let log = size.ilog2() as usize;
    let quarter = (s >> (log - 2)) & 3;
    (EXACT + (log - 5) * 4 + quarter).min(BINS - 1)
}

/// The first list whose chunks all hold `size` cells.
fn bin_that_fits(size: u32) -> usize {
    let s = size as usize;
    if s < EXACT {
        return s;
    }
    let round = (1usize << (size.ilog2() - 2)) - 1;
    bin_of((s + round) as u32)
}

/// The allocator over one block.
#[derive(Debug)]
pub struct Heap<C> {
    cells: C,
    total: u32,
    heads: [u32; BINS],
    map: u128,
    used: u32,
    peak: u32,
}

impl<C: Cells> Heap<C> {
    /// Takes over `cells` (what was in them is lost). At most 128 MiB of them are used.
    pub fn new(cells: C) -> Self {
        let total = cells.len().min(MAX_CELLS) as u32;
        let mut h = Self {
            cells,
            total,
            heads: [NONE; BINS],
            map: 0,
            used: 0,
            peak: 0,
        };
        // The chunk lies inside `total`, so this cannot fail; if it did, the heap stays empty.
        if total >= 2 && h.put_free(0, total - 1, NONE).is_err() {
            h.heads = [NONE; BINS];
            h.map = 0;
        }
        h
    }

    /// The memory under it.
    pub fn cells(&self) -> &C {
        &self.cells
    }

    /// Bytes in use, with the headers.
    pub fn used_bytes(&self) -> usize {
        self.used as usize * CELL
    }

    /// The most bytes that were in use at once, with the headers.
    pub fn peak_bytes(&self) -> usize {
        self.peak as usize * CELL
    }

    /// Bytes in the block.
    pub fn total_bytes(&self) -> usize {
        self.total as usize * CELL
    }

    /// The chunk header at `at`. Its chunk lies inside the block and is not empty.
    fn header(&self, at: u32) -> Result<Header, Damaged> {
        let h = Header::unpack(self.cells.get(at as usize)?);
        // `at` is below 2^24 (the read above worked) and the size below 2^31: no overflow.
        if h.size == 0 || at + 1 + h.size > self.total {
            return Err(Damaged);
        }
        Ok(h)
    }

    fn set_header(&mut self, at: u32, h: Header) -> Result<(), Damaged> {
        self.cells.set(at as usize, h.pack())
    }

    /// A free chunk's links: the next chunk of its list, and the one before.
    fn links(&self, at: u32) -> Result<(u32, u32), Damaged> {
        let v = self.cells.get(at as usize + 1)?;
        Ok((v as u32, (v >> 32) as u32))
    }

    fn set_links(&mut self, at: u32, next: u32, prev: u32) -> Result<(), Damaged> {
        self.cells
            .set(at as usize + 1, u64::from(prev) << 32 | u64::from(next))
    }

    /// Writes a free chunk at `at` and puts it on its list; the chunk after it learns of it.
    fn put_free(&mut self, at: u32, size: u32, prev: u32) -> Result<(), Damaged> {
        self.set_header(
            at,
            Header {
                size,
                used: false,
                prev,
            },
        )?;
        self.tell_next(at, size)?;
        let bin = bin_of(size);
        let head = self.heads[bin];
        self.set_links(at, head, NONE)?;
        if head != NONE {
            let (next, _) = self.links(head)?;
            self.set_links(head, next, at)?;
        }
        self.heads[bin] = at;
        self.map |= 1 << bin;
        Ok(())
    }

    /// The chunk after the one at `at` has it as its neighbour.
    fn tell_next(&mut self, at: u32, size: u32) -> Result<(), Damaged> {
        let next = at + 1 + size;
        if next < self.total {
            let h = self.header(next)?;
            self.set_header(next, Header { prev: at, ..h })?;
        }
        Ok(())
    }

    /// Takes the free chunk at `at` off its list.
    fn unlink(&mut self, at: u32) -> Result<(), Damaged> {
        let bin = bin_of(self.header(at)?.size);
        let (next, prev) = self.links(at)?;
        if next != NONE {
            let (after, _) = self.links(next)?;
            self.set_links(next, after, prev)?;
        }
        if prev != NONE {
            let (_, before) = self.links(prev)?;
            self.set_links(prev, next, before)?;
        } else {
            self.heads[bin] = next;
            if next == NONE {
                self.map &= !(1 << bin);
            }
        }
        Ok(())
    }

    /// A free chunk of at least `size` cells, still on its list.
    fn find(&self, size: u32) -> Result<Option<u32>, Damaged> {
        let bin = bin_that_fits(size);
        let fits = if bin < BINS {
            self.map >> bin << bin
        } else {
            0
        };
        if fits != 0 {
            let at = self.heads[fits.trailing_zeros() as usize];
            // The last list has no upper size, so its chunks are checked as below.
            if self.header(at)?.size >= size {
                return Ok(Some(at));
            }
        }
        // The list below may still hold one that fits. A chunk takes two cells at least, so a
        // sound list is no longer than this.
        let mut at = self.heads[bin_of(size)];
        for _ in 0..=self.total / 2 {
            if at == NONE {
                return Ok(None);
            }
            if self.header(at)?.size >= size {
                return Ok(Some(at));
            }
            at = self.links(at)?.0;
        }
        Err(Damaged)
    }

    /// Marks the chunk at `at` (`have` cells, off the lists) used with `size` cells and frees
    /// what is over, when that makes a chunk.
    fn settle(&mut self, at: u32, have: u32, size: u32, prev: u32) -> Result<(), Damaged> {
        let over = have.checked_sub(size).ok_or(Damaged)?;
        let keep = if over >= 2 { size } else { have };
        self.set_header(
            at,
            Header {
                size: keep,
                used: true,
                prev,
            },
        )?;
        self.used = self.used.saturating_add(keep + 1);
        self.peak = self.peak.max(self.used);
        if keep < have {
            self.put_free(at + 1 + keep, have - keep - 1, at)
        } else {
            self.tell_next(at, keep)
        }
    }

    /// The cells `bytes` need: at least one (a free chunk's links live there).
    fn cells_for(&self, bytes: usize) -> Option<u32> {
        let n = bytes.div_ceil(CELL).max(1);
        (n < self.total as usize).then_some(n as u32)
    }

    /// Allocates `bytes`: the index of the first payload cell, or `None` when nothing fits.
    ///
    /// # Errors
    ///
    /// [`Damaged`] when the block was overwritten.
    pub fn alloc(&mut self, bytes: usize) -> Result<Option<usize>, Damaged> {
        let Some(size) = self.cells_for(bytes) else {
            return Ok(None);
        };
        let Some(at) = self.find(size)? else {
            return Ok(None);
        };
        let h = self.header(at)?;
        if h.used {
            return Err(Damaged);
        }
        self.unlink(at)?;
        self.settle(at, h.size, size, h.prev)?;
        Ok(Some(at as usize + 1))
    }

    /// The header of the allocation at payload cell `payload`, which must be in use and known to
    /// the chunk after it (an overrun would have hit that one first).
    fn taken(&self, payload: usize) -> Result<(u32, Header), Damaged> {
        let at = u32::try_from(payload)
            .ok()
            .and_then(|p| p.checked_sub(1))
            .ok_or(Damaged)?;
        let h = self.header(at)?;
        let next = at + 1 + h.size;
        if !h.used || (next < self.total && self.header(next)?.prev != at) {
            return Err(Damaged);
        }
        Ok((at, h))
    }

    /// The free cells right behind the chunk at `at`, its header included; 0: none.
    fn room_after(&self, at: u32, size: u32) -> Result<u32, Damaged> {
        let next = at + 1 + size;
        if next >= self.total {
            return Ok(0);
        }
        let n = self.header(next)?;
        Ok(if n.used { 0 } else { n.size + 1 })
    }

    /// Frees the allocation at payload cell `payload` (from [`Heap::alloc`] or
    /// [`Heap::realloc`]).
    ///
    /// # Errors
    ///
    /// [`Damaged`] when there is no such allocation, or the block was overwritten.
    pub fn free(&mut self, payload: usize) -> Result<(), Damaged> {
        let (mut at, h) = self.taken(payload)?;
        self.used = self.used.checked_sub(h.size + 1).ok_or(Damaged)?;
        let (mut size, mut prev) = (h.size, h.prev);
        let room = self.room_after(at, size)?;
        if room != 0 {
            self.unlink(at + 1 + size)?;
            size += room;
        }
        if prev != NONE {
            let p = self.header(prev)?;
            if prev + 1 + p.size != at {
                return Err(Damaged);
            }
            if !p.used {
                self.unlink(prev)?;
                at = prev;
                size += p.size + 1;
                prev = p.prev;
            }
        }
        self.put_free(at, size, prev)
    }

    /// Resizes the allocation at `payload` to `bytes`, in place where it can. `None`: nothing
    /// fits, and the allocation is as it was. Making it smaller always succeeds.
    ///
    /// # Errors
    ///
    /// [`Damaged`] when there is no such allocation, or the block was overwritten.
    pub fn realloc(&mut self, payload: usize, bytes: usize) -> Result<Option<usize>, Damaged> {
        let (at, h) = self.taken(payload)?;
        let Some(size) = self.cells_for(bytes) else {
            return Ok(None);
        };
        let room = self.room_after(at, h.size)?;
        if size <= h.size + room {
            // A small shrink with no free neighbour frees nothing: leave it.
            if size <= h.size && room == 0 && h.size - size < 2 {
                return Ok(Some(payload));
            }
            if room != 0 {
                self.unlink(at + 1 + h.size)?;
            }
            self.used = self.used.checked_sub(h.size + 1).ok_or(Damaged)?;
            self.settle(at, h.size + room, size, h.prev)?;
            return Ok(Some(payload));
        }
        let Some(new) = self.alloc(bytes)? else {
            return Ok(None);
        };
        self.cells.copy(payload, new, h.size as usize)?;
        self.free(payload)?;
        Ok(Some(new))
    }

    /// Walks the whole block and checks that the chunks, their neighbours, the lists and the
    /// figures agree. For tests.
    pub fn check(&self) -> bool {
        self.walk().unwrap_or(false)
    }

    fn walk(&self) -> Result<bool, Damaged> {
        let (mut at, mut prev, mut used, mut free) = (0u32, NONE, 0u32, 0u32);
        let mut last_free = false;
        if self.total < 2 {
            return Ok(true);
        }
        while at < self.total {
            let h = self.header(at)?;
            if h.prev != prev || (last_free && !h.used) {
                return Ok(false);
            }
            if h.used {
                used += h.size + 1;
            } else {
                free += 1;
            }
            last_free = !h.used;
            prev = at;
            at += h.size + 1;
        }
        let mut listed = 0;
        for (bin, &head) in self.heads.iter().enumerate() {
            if (head != NONE) != (self.map >> bin & 1 != 0) {
                return Ok(false);
            }
            let (mut at, mut before) = (head, NONE);
            while at != NONE {
                let h = self.header(at)?;
                let (next, prev) = self.links(at)?;
                if h.used || bin_of(h.size) != bin || prev != before {
                    return Ok(false);
                }
                listed += 1;
                if listed > free {
                    return Ok(false);
                }
                before = at;
                at = next;
            }
        }
        Ok(at == self.total && used == self.used && listed == free)
    }
}

#[cfg(test)]
mod tests {
    use std::vec;
    use std::vec::Vec;

    use super::*;

    impl Cells for Vec<u64> {
        fn len(&self) -> usize {
            Vec::len(self)
        }
        fn get(&self, i: usize) -> Result<u64, Damaged> {
            <[u64]>::get(self, i).copied().ok_or(Damaged)
        }
        fn set(&mut self, i: usize, v: u64) -> Result<(), Damaged> {
            *self.get_mut(i).ok_or(Damaged)? = v;
            Ok(())
        }
        fn copy(&mut self, from: usize, to: usize, n: usize) -> Result<(), Damaged> {
            if from.abs_diff(to) < n || from.max(to) + n > Vec::len(self) {
                return Err(Damaged);
            }
            self.copy_within(from..from + n, to);
            Ok(())
        }
    }

    fn heap(cells: usize) -> Heap<Vec<u64>> {
        Heap::new(vec![0xDEAD_BEEF_DEAD_BEEF; cells])
    }

    fn alloc(h: &mut Heap<Vec<u64>>, bytes: usize) -> Option<usize> {
        h.alloc(bytes).expect("sound")
    }

    fn realloc(h: &mut Heap<Vec<u64>>, at: usize, bytes: usize) -> Option<usize> {
        h.realloc(at, bytes).expect("sound")
    }

    #[test]
    fn empty_and_tiny_blocks_allocate_nothing() {
        for n in 0..2 {
            let mut h = heap(n);
            assert_eq!(alloc(&mut h, 1), None);
            assert!(h.check());
        }
        let mut h = heap(2);
        assert_eq!(alloc(&mut h, 8), Some(1));
        assert_eq!(alloc(&mut h, 1), None);
        assert!(h.check());
    }

    #[test]
    fn the_cap_holds_and_everything_comes_back() {
        let mut h = heap(1024);
        assert_eq!(alloc(&mut h, 1024 * 8), None);
        assert_eq!(alloc(&mut h, usize::MAX), None);
        let whole = alloc(&mut h, 1023 * 8).expect("the whole block fits once");
        assert_eq!(h.used_bytes(), h.total_bytes());
        assert_eq!(alloc(&mut h, 1), None);
        h.free(whole).expect("sound");
        assert_eq!(h.used_bytes(), 0);
        assert_eq!(h.peak_bytes(), 1024 * 8);
        assert!(h.check());
        assert!(alloc(&mut h, 1023 * 8).is_some());
    }

    #[test]
    fn a_chunk_from_the_list_below_is_found() {
        // 100 cells sit in a list that also holds smaller sizes than a request for 99 may take.
        let mut h = heap(101);
        assert!(alloc(&mut h, 99 * 8).is_some());
        assert!(h.check());
    }

    #[test]
    fn neighbours_merge_in_every_order() {
        for order in [
            [0, 1, 2],
            [0, 2, 1],
            [1, 0, 2],
            [1, 2, 0],
            [2, 0, 1],
            [2, 1, 0],
        ] {
            let mut h = heap(64);
            let p: Vec<_> = (0..3).map(|_| alloc(&mut h, 80).expect("fits")).collect();
            for i in order {
                h.free(p[i]).expect("sound");
                assert!(h.check());
            }
            assert!(alloc(&mut h, 63 * 8).is_some(), "one chunk again");
        }
    }

    #[test]
    fn realloc_grows_in_place_moves_and_keeps_the_data() {
        let mut h = heap(256);
        let a = alloc(&mut h, 16).expect("fits");
        h.cells[a] = 1;
        h.cells[a + 1] = 2;
        assert_eq!(
            realloc(&mut h, a, 160),
            Some(a),
            "the free rest is next to it"
        );
        let b = alloc(&mut h, 8).expect("fits");
        let moved = realloc(&mut h, a, 400).expect("fits elsewhere");
        assert_ne!(moved, a);
        assert_eq!((h.cells[moved], h.cells[moved + 1]), (1, 2));
        assert_eq!(realloc(&mut h, moved, 100_000), None, "does not fit");
        assert_eq!((h.cells[moved], h.cells[moved + 1]), (1, 2), "untouched");
        assert_eq!(
            realloc(&mut h, moved, 8),
            Some(moved),
            "smaller always works"
        );
        h.free(b).expect("sound");
        h.free(moved).expect("sound");
        assert_eq!(h.used_bytes(), 0);
        assert!(h.check());
    }

    /// A long random run against a model: contents stay, nothing overlaps, the figures agree.
    #[test]
    fn random_use_keeps_every_byte() {
        let mut h = heap(8192);
        let mut live: Vec<(usize, usize, u64)> = Vec::new();
        let mut x = 0x1234_5678u32;
        let mut rng = move || {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            x as usize
        };
        let (mut failed, mut moved) = (0, 0);
        for round in 0..60_000u64 {
            let bytes = match rng() % 10 {
                0 => rng() % 9000,
                1..=3 => rng() % 600,
                _ => rng() % 60,
            };
            let cells = bytes.div_ceil(CELL).max(1);
            match rng() % 5 {
                0 | 1 => match alloc(&mut h, bytes) {
                    Some(p) => {
                        (p..p + cells).for_each(|c| h.cells[c] = round);
                        live.push((p, cells, round));
                    }
                    None => failed += 1,
                },
                2 if !live.is_empty() => {
                    let k = rng() % live.len();
                    let (p, old, tag) = live[k];
                    if let Some(new) = realloc(&mut h, p, bytes) {
                        moved += usize::from(new != p);
                        let kept = old.min(cells);
                        assert!((new..new + kept).all(|c| h.cells[c] == tag));
                        (new..new + cells).for_each(|c| h.cells[c] = tag);
                        live[k] = (new, cells, tag);
                    } else {
                        assert!(cells > old, "a shrink never fails");
                    }
                }
                _ if !live.is_empty() => {
                    let (p, n, tag) = live.swap_remove(rng() % live.len());
                    assert!((p..p + n).all(|c| h.cells[c] == tag));
                    h.free(p).expect("sound");
                }
                _ => {}
            }
            if round % 64 == 0 {
                assert!(h.check(), "round {round}");
            }
        }
        assert!(failed > 0 && moved > 0, "the run reached the cap and moves");
        for (p, n, tag) in live {
            assert!((p..p + n).all(|c| h.cells[c] == tag));
            h.free(p).expect("sound");
        }
        assert_eq!(h.used_bytes(), 0);
        assert!(h.check());
        assert!(alloc(&mut h, 8191 * 8).is_some());
    }

    #[test]
    fn what_is_not_an_allocation_is_refused() {
        let mut h = heap(64);
        let p = alloc(&mut h, 80).expect("fits");
        for wrong in [0, p + 1, 63, 64, usize::MAX] {
            assert_eq!(h.free(wrong), Err(Damaged), "{wrong}");
            assert_eq!(h.realloc(wrong, 8), Err(Damaged), "{wrong}");
        }
        assert!(h.check(), "a refusal changes nothing");
        assert_eq!(h.free(p), Ok(()));
        assert_eq!(h.free(p), Err(Damaged), "freed twice");
    }

    /// Every cell of the block overwritten in turn, with any value: no call may panic, leave the
    /// block or never end. (Debug builds also trap a wrapped sum.)
    #[test]
    fn a_damaged_block_is_noticed_or_harmless() {
        let bad = [
            0,
            1,
            u64::MAX,
            u64::from(u32::MAX),
            0xFFFF_FFFF << 32,
            5 << 32 | 3,
            64 << 1,
            0x8000_0000_8000_0001,
        ];
        let mut noticed = 0;
        for cell in 0..64 {
            for v in bad {
                let mut h = heap(64);
                let p: Vec<_> = (0..6).filter_map(|_| alloc(&mut h, 40)).collect();
                h.free(p[1]).expect("sound");
                h.free(p[3]).expect("sound");
                h.cells[cell] = v;
                let r = [
                    h.free(p[2]),
                    h.alloc(24).map(drop),
                    h.realloc(p[4], 100).map(drop),
                    h.alloc(8).map(drop),
                    h.free(p[0]),
                ];
                noticed += usize::from(r.contains(&Err(Damaged)));
            }
        }
        assert!(noticed > 40, "{noticed}");
    }
}
