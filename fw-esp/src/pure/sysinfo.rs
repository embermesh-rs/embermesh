//! The pure parts of the T-Deck's System info: the length of an ESP-IDF application image from
//! its header, the range of the main stack to paint, and the high-water mark of a painted stack.

/// First byte of an ESP-IDF image.
pub const IMAGE_MAGIC: u8 = 0xE9;
/// Bytes of the image header (the common header, 8, plus the extended one, 16).
pub const HEADER_LEN: usize = 24;
/// Most segments an image has (ESP-IDF `ESP_IMAGE_MAX_SEGMENTS`).
pub const MAX_SEGMENTS: u8 = 16;
/// Bytes of the SHA-256 digest that follows the checksum when the header says it is appended.
pub const DIGEST_LEN: u32 = 32;
/// Bytes of a segment's header: load address and data length.
pub const SEGMENT_HEADER_LEN: usize = 8;

/// The length of the application image that starts at offset 0 of a slot `slot_len` bytes long,
/// read with `read(offset, buf)` (which says whether it filled `buf`).
///
/// The image is the header, the segments (each an 8-byte header and its data), the padding that
/// brings the checksum byte to the end of a 16-byte block, and, when the header's last byte says
/// so, the 32-byte digest. `None` if the magic byte is wrong, the segment count is out of range,
/// a read fails, or the image would not fit the slot.
pub fn image_len(slot_len: u32, mut read: impl FnMut(u32, &mut [u8]) -> bool) -> Option<u32> {
    let mut head = [0u8; HEADER_LEN];
    if slot_len < HEADER_LEN as u32 || !read(0, &mut head) {
        return None;
    }
    if head[0] != IMAGE_MAGIC || head[1] == 0 || head[1] > MAX_SEGMENTS {
        return None;
    }
    let mut pos = HEADER_LEN as u32;
    for _ in 0..head[1] {
        let mut seg = [0u8; SEGMENT_HEADER_LEN];
        if pos.checked_add(SEGMENT_HEADER_LEN as u32)? > slot_len || !read(pos, &mut seg) {
            return None;
        }
        let data = u32::from_le_bytes([seg[4], seg[5], seg[6], seg[7]]);
        pos = pos
            .checked_add(SEGMENT_HEADER_LEN as u32)?
            .checked_add(data)?;
        if pos > slot_len {
            return None;
        }
    }
    // The checksum byte closes the last 16-byte block.
    let mut len = pos.checked_add(1)?.checked_next_multiple_of(16)?;
    if head[HEADER_LEN - 1] == 1 {
        len = len.checked_add(DIGEST_LEN)?;
    }
    (len <= slot_len).then_some(len)
}

/// The part of the main stack to paint: `(low, high)`, word aligned, `low` inclusive and `high`
/// exclusive, in bytes of address.
///
/// `end` and `start` are the stack's low and high ends, `guard` the address of the guard word
/// (which a watchpoint guards, so it and everything below it is never painted), `sp` an address
/// in the painter's own frame, and `margin` the bytes left unpainted below `sp`.
///
/// `low` is the first word above the guard word; `high` is `sp - margin` rounded down. `None`
/// (paint nothing) unless `end <= guard`, `sp` lies inside the stack (`end <= sp < start`) and
/// `low < high`: a guard word below the stack, a stack pointer elsewhere (another stack, or a
/// second call), a stack smaller than the guard plus the margin, or arithmetic that wraps.
pub fn paint_range(
    end: usize,
    start: usize,
    guard: usize,
    sp: usize,
    margin: usize,
) -> Option<(usize, usize)> {
    let low = guard.checked_add(4)?.checked_next_multiple_of(4)?;
    let high = sp.saturating_sub(margin) & !3;
    (end <= guard && end <= sp && sp < start && low < high).then_some((low, high))
}

/// How many words at the start of a painted region still hold `paint`: the stack grows down
/// toward the region's low end, so the words from there up to the first changed one were never
/// used. `word(i)` reads word `i` (0 is the lowest address).
pub fn untouched_words(words: usize, mut word: impl FnMut(usize) -> u32, paint: u32) -> usize {
    (0..words).take_while(|&i| word(i) == paint).count()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An image: `segs` data lengths, `digest` appended or not.
    fn image(segs: &[u32], digest: bool) -> std::vec::Vec<u8> {
        let mut v = std::vec![0u8; HEADER_LEN];
        v[0] = IMAGE_MAGIC;
        v[1] = segs.len() as u8;
        v[23] = u8::from(digest);
        for &n in segs {
            v.extend_from_slice(&0x3C00_0000u32.to_le_bytes());
            v.extend_from_slice(&n.to_le_bytes());
            v.extend(std::iter::repeat_n(0xAB, n as usize));
        }
        v.push(0); // the checksum, after the padding to the block end
        while v.len() % 16 != 0 {
            v.insert(v.len() - 1, 0);
        }
        if digest {
            v.extend(std::iter::repeat_n(0xCD, DIGEST_LEN as usize));
        }
        v
    }

    fn len_of(img: &[u8], slot: u32) -> Option<u32> {
        image_len(slot, |off, buf| {
            let o = off as usize;
            match img.get(o..o + buf.len()) {
                Some(s) => {
                    buf.copy_from_slice(s);
                    true
                }
                None => false,
            }
        })
    }

    #[test]
    fn the_length_matches_a_built_image() {
        for segs in [&[100u32][..], &[0, 16, 4000, 7][..], &[1; 16][..]] {
            for digest in [false, true] {
                let img = image(segs, digest);
                assert_eq!(
                    len_of(&img, 1 << 20),
                    Some(img.len() as u32),
                    "{segs:?} digest {digest}"
                );
            }
        }
    }

    #[test]
    fn an_image_that_ends_on_a_block_boundary_gets_a_whole_block_for_its_checksum() {
        // 24 + 8 + 15 = 47 bytes, the checksum is byte 48 -> 48 total.
        assert_eq!(len_of(&image(&[15], false), 4096), Some(48));
        // 24 + 8 + 16 = 48: the checksum starts the next block -> 64.
        assert_eq!(len_of(&image(&[16], false), 4096), Some(64));
    }

    #[test]
    fn a_bad_header_has_no_length() {
        let mut img = image(&[100], true);
        let good = img.clone();
        img[0] = 0;
        assert_eq!(len_of(&img, 4096), None, "magic");
        let mut img = good.clone();
        img[1] = 0;
        assert_eq!(len_of(&img, 4096), None, "no segments");
        img[1] = 17;
        assert_eq!(len_of(&img, 4096), None, "too many segments");
        assert_eq!(len_of(&[], 4096), None, "unreadable");
        assert_eq!(len_of(&good, 10), None, "a slot smaller than the header");
    }

    #[test]
    fn an_image_larger_than_its_slot_is_refused() {
        let img = image(&[1000], true);
        let n = img.len() as u32;
        assert_eq!(len_of(&img, n), Some(n));
        assert_eq!(len_of(&img, n - 1), None);
        // A segment whose length runs past the slot, or wraps the address arithmetic.
        let mut bad = image(&[100], false);
        bad[HEADER_LEN + 4..HEADER_LEN + 8].copy_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(len_of(&bad, u32::MAX), None);
        assert_eq!(len_of(&bad, 4096), None);
    }

    const M: usize = 1024;
    // A stack of 64 KiB at 0x3FC9_0000, guard word at its low end plus 0x3C.
    const END: usize = 0x3FC9_0000;
    const START: usize = END + 0x1_0000;
    const GUARD: usize = END + 0x3C;

    #[test]
    fn the_range_runs_from_above_the_guard_to_the_margin_under_sp() {
        let sp = START - 0x200;
        assert_eq!(
            paint_range(END, START, GUARD, sp, M),
            Some((GUARD + 4, sp - M))
        );
    }

    #[test]
    fn a_stack_pointer_outside_the_stack_paints_nothing() {
        assert_eq!(paint_range(END, START, GUARD, START, M), None, "at the top");
        assert_eq!(paint_range(END, START, GUARD, START + 64, M), None, "above");
        assert_eq!(paint_range(END, START, GUARD, END - 1, M), None, "below");
        assert_eq!(paint_range(END, START, GUARD, 0, M), None, "zero");
        // The last word of the stack is inside.
        assert!(paint_range(END, START, GUARD, START - 4, M).is_some());
        // sp inside the margin of the guard: nothing is left to paint.
        assert_eq!(paint_range(END, START, GUARD, GUARD + 4 + M, M), None);
        assert!(paint_range(END, START, GUARD, GUARD + 8 + M, M).is_some());
    }

    #[test]
    fn a_stack_smaller_than_the_margin_paints_nothing() {
        let (end, start) = (0x1000, 0x1000 + 512);
        assert_eq!(paint_range(end, start, end, start - 4, M), None);
        // The margin larger than sp itself does not wrap.
        assert_eq!(paint_range(0, 512, 0, 100, M), None);
        assert_eq!(paint_range(0, usize::MAX, 0, 100, usize::MAX), None);
    }

    #[test]
    fn the_guard_at_the_stack_end_starts_the_range_one_word_up() {
        let sp = START - 16;
        assert_eq!(paint_range(END, START, END, sp, M), Some((END + 4, sp - M)));
        // A guard below the stack is not the stack's guard.
        assert_eq!(paint_range(END, START, END - 4, sp, M), None);
        // A guard at the top leaves no room.
        assert_eq!(paint_range(END, START, START - 4, sp, M), None);
        assert_eq!(paint_range(END, START, START, sp, M), None);
        assert_eq!(paint_range(END, START, usize::MAX, sp, M), None, "wraps");
    }

    #[test]
    fn unaligned_inputs_give_word_aligned_bounds() {
        for g in 0..4 {
            for s in 0..4 {
                let sp = START - 0x400 + s;
                let (lo, hi) = paint_range(END, START, GUARD + g, sp, M).unwrap();
                assert_eq!((lo % 4, hi % 4), (0, 0), "guard +{g}, sp +{s}");
                // The guard word itself is never inside; the margin is never touched.
                assert!(lo >= GUARD + g + 4 && hi <= sp - M, "guard +{g}, sp +{s}");
                assert!(lo < GUARD + g + 8 && hi > sp - M - 4, "tight: +{g}, +{s}");
            }
        }
    }

    #[test]
    fn a_range_of_one_word_is_the_smallest() {
        // low = GUARD + 4, high = low + 4.
        let sp = GUARD + 4 + 4 + M;
        assert_eq!(
            paint_range(END, START, GUARD, sp, M),
            Some((GUARD + 4, GUARD + 8))
        );
        assert_eq!(paint_range(END, START, GUARD, sp - 1, M), None);
        assert_eq!(paint_range(END, START, GUARD, sp - 4, M), None);
    }

    #[test]
    fn untouched_words_stop_at_the_first_change() {
        const P: u32 = 0xA5A5_A5A5;
        let mut mem = [P; 8];
        assert_eq!(untouched_words(8, |i| mem[i], P), 8);
        mem[5] = 1;
        mem[2] = 9;
        assert_eq!(untouched_words(8, |i| mem[i], P), 2);
        mem[0] = 0;
        assert_eq!(untouched_words(8, |i| mem[i], P), 0);
        assert_eq!(untouched_words(0, |_| unreachable!(), P), 0);
        // Stops reading at the first change.
        let mut reads = 0;
        let n = untouched_words(
            100,
            |i| {
                reads += 1;
                if i < 3 { P } else { 0 }
            },
            P,
        );
        assert_eq!((n, reads), (3, 4));
    }
}
