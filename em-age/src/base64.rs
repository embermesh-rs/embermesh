//! Canonical unpadded base64 (RFC 4648 standard alphabet), as age uses it.
//!
//! The decoder accepts exactly the strings the encoder produces: no `=` padding, no whitespace,
//! no length that leaves a lone character, and no set bits in the unused low bits of the last
//! character. age requires this, so that a header has a single valid encoding and its MAC
//! covers exactly what was parsed.

use alloc::vec::Vec;

const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// The length of the unpadded encoding of `n` bytes.
pub(crate) const fn encoded_len(n: usize) -> usize {
    (n * 4).div_ceil(3)
}

/// Encodes `src` into the start of `dst` and returns the number of bytes written.
///
/// `dst` must hold at least [`encoded_len`]`(src.len())` bytes; the callers size it from that.
pub(crate) fn encode_into(src: &[u8], dst: &mut [u8]) -> usize {
    let mut n = 0;
    for group in src.chunks(3) {
        let b0 = group[0];
        let b1 = group.get(1).copied().unwrap_or(0);
        let b2 = group.get(2).copied().unwrap_or(0);
        let sextets = [
            b0 >> 2,
            ((b0 & 0x03) << 4) | (b1 >> 4),
            ((b1 & 0x0f) << 2) | (b2 >> 6),
            b2 & 0x3f,
        ];
        for &s in &sextets[..group.len() + 1] {
            dst[n] = ALPHABET[usize::from(s)];
            n += 1;
        }
    }
    n
}

/// The 6-bit value of one alphabet character, or `None` for anything else.
fn value(c: u8) -> Option<u8> {
    match c {
        b'A'..=b'Z' => Some(c - b'A'),
        b'a'..=b'z' => Some(c - b'a' + 26),
        b'0'..=b'9' => Some(c - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

/// Whether every byte of `s` is a base64 alphabet character (no padding).
pub(crate) fn is_alphabet(s: &[u8]) -> bool {
    s.iter().all(|&c| value(c).is_some())
}

/// Decodes canonical unpadded base64 and appends the bytes to `out`.
///
/// Returns `None` for any character outside the alphabet (including `=`), a length of 1 modulo
/// 4, or non-zero unused bits in the final character.
pub(crate) fn decode_append(s: &[u8], out: &mut Vec<u8>) -> Option<()> {
    if s.len() % 4 == 1 {
        return None;
    }
    for group in s.chunks(4) {
        let mut acc: u32 = 0;
        for &c in group {
            acc = (acc << 6) | u32::from(value(c)?);
        }
        // `group.len()` is 2, 3 or 4 here: 2 chars carry 1 byte + 4 spare bits, 3 carry 2 bytes
        // + 2 spare bits, 4 carry 3 bytes.
        let (bytes, spare) = match group.len() {
            2 => (1, 4),
            3 => (2, 2),
            _ => (3, 0),
        };
        if acc & ((1 << spare) - 1) != 0 {
            return None;
        }
        acc >>= spare;
        for i in (0..bytes).rev() {
            out.push((acc >> (8 * i)) as u8);
        }
    }
    Some(())
}

/// Decodes canonical unpadded base64 into exactly `N` bytes.
pub(crate) fn decode_exact<const N: usize>(s: &[u8]) -> Option<[u8; N]> {
    if s.len() != encoded_len(N) {
        return None;
    }
    let mut v = Vec::with_capacity(N);
    decode_append(s, &mut v)?;
    v.try_into().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    fn enc(src: &[u8]) -> Vec<u8> {
        let mut out = vec![0; encoded_len(src.len())];
        let n = encode_into(src, &mut out);
        assert_eq!(n, out.len());
        out
    }

    fn dec(s: &[u8]) -> Option<Vec<u8>> {
        let mut v = Vec::new();
        decode_append(s, &mut v).map(|()| v)
    }

    #[test]
    fn rfc4648_vectors_unpadded() {
        let cases: [(&[u8], &[u8]); 7] = [
            (b"", b""),
            (b"f", b"Zg"),
            (b"fo", b"Zm8"),
            (b"foo", b"Zm9v"),
            (b"foob", b"Zm9vYg"),
            (b"fooba", b"Zm9vYmE"),
            (b"foobar", b"Zm9vYmFy"),
        ];
        for (plain, coded) in cases {
            assert_eq!(enc(plain), coded);
            assert_eq!(dec(coded).as_deref(), Some(plain));
        }
    }

    #[test]
    fn all_byte_values_round_trip() {
        let all: Vec<u8> = (0..=255).collect();
        for len in 0..all.len() {
            assert_eq!(dec(&enc(&all[..len])).as_deref(), Some(&all[..len]));
        }
    }

    #[test]
    fn rejects_non_canonical() {
        assert_eq!(dec(b"Zg=="), None, "padding");
        assert_eq!(dec(b"Zh"), None, "spare bits set");
        assert_eq!(dec(b"Zm9"), None, "spare bits set (2 bytes)");
        assert_eq!(dec(b"Z"), None, "lone character");
        assert_eq!(dec(b"Zm9vY"), None, "lone character after a group");
        assert_eq!(dec(b"Zm 9v"), None, "space");
        assert_eq!(dec(b"Zm9v\n"), None, "newline");
        assert_eq!(dec(b"Zm-_"), None, "URL-safe alphabet");
    }

    #[test]
    fn decode_exact_checks_length() {
        assert_eq!(decode_exact::<3>(b"Zm9v"), Some(*b"foo"));
        assert_eq!(decode_exact::<2>(b"Zm9v"), None);
        assert_eq!(decode_exact::<4>(b"Zm9v"), None);
    }
}
