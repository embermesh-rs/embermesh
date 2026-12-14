//! The pure parts of the T-Deck's System info: the length of an ESP-IDF application image from
//! its header, and the high-water mark of a painted stack.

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
