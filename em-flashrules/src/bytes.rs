//! Bounded little-endian reads and region helpers. Every read returns `None` instead of
//! panicking when it would reach past the end of the input.

use alloc::vec::Vec;

use crate::Region;

/// The `len` bytes at `at`, if they are all there.
pub(crate) fn slice(b: &[u8], at: usize, len: usize) -> Option<&[u8]> {
    b.get(at..at.checked_add(len)?)
}

/// The little-endian `u16` at `at`.
pub(crate) fn le16(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(slice(b, at, 2)?.try_into().ok()?))
}

/// The little-endian `u32` at `at`.
pub(crate) fn le32(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(slice(b, at, 4)?.try_into().ok()?))
}

/// A `u32` offset as a `usize` (always possible on the 32- and 64-bit targets this runs on).
pub(crate) fn idx(n: u32) -> Option<usize> {
    usize::try_from(n).ok()
}

/// Sorts `spans` by address and joins the adjacent ones. Returns the first pair that overlaps
/// instead, as `Err((earlier, later))`.
pub(crate) fn merge(mut spans: Vec<Region>) -> Result<Vec<Region>, (Region, Region)> {
    spans.sort_unstable_by_key(|r| (r.addr, r.len));
    let mut out: Vec<Region> = Vec::with_capacity(spans.len());
    for s in spans {
        if let Some(last) = out.last_mut() {
            if s.overlaps(last) {
                return Err((*last, s));
            }
            if last.end() == u64::from(s.addr)
                && let Some(len) = last.len.checked_add(s.len)
            {
                last.len = len;
                continue;
            }
        }
        out.push(s);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    #[test]
    fn reads_stop_at_the_end() {
        let b = [1u8, 2, 3, 4, 5];
        assert_eq!(le16(&b, 3), Some(0x0504));
        assert_eq!(le16(&b, 4), None);
        assert_eq!(le32(&b, 1), Some(0x0504_0302));
        assert_eq!(le32(&b, 2), None);
        assert_eq!(le32(&b, usize::MAX), None);
        assert_eq!(slice(&b, usize::MAX, 2), None);
        assert_eq!(slice(&b, 5, 0), Some(&[][..]));
    }

    #[test]
    fn merge_joins_neighbours_and_finds_overlaps() {
        let r = Region::new;
        assert_eq!(
            merge(vec![r(16, 16), r(0, 16), r(64, 4)]),
            Ok(vec![r(0, 32), r(64, 4)])
        );
        assert_eq!(merge(vec![r(0, 16), r(8, 16)]), Err((r(0, 16), r(8, 16))));
        assert_eq!(merge(vec![r(0, 16), r(0, 16)]), Err((r(0, 16), r(0, 16))));
        assert_eq!(merge(vec![]), Ok(vec![]));
        // A join that would not fit a u32 length stays two spans.
        assert_eq!(
            merge(vec![r(0, u32::MAX), r(u32::MAX, 1)]),
            Ok(vec![r(0, u32::MAX), r(u32::MAX, 1)])
        );
    }
}
