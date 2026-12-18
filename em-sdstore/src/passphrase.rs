//! Backup passphrases: 8 words of the BIP39 English list (88 bits), lowercase, joined with `-`.
//!
//! Each word index is exactly 11 bits of one 11-byte draw from the RNG, so every word is
//! uniform over the 2048 words. The passphrase lives in a fixed array that is wiped on drop;
//! there is no `String` copy.

use core::fmt;

use rand_core::CryptoRng;
use zeroize::{Zeroize, ZeroizeOnDrop};

/// Words in a passphrase.
pub const WORDS: usize = 8;
/// The longest passphrase: 8 words of at most 8 letters and 7 dashes.
pub const MAX_LEN: usize = WORDS * 8 + WORDS - 1;

/// The BIP39 English word list (2048 words, one per line; SHA-256
/// 2f5eed53a4727b4bf8880d8f3f199efc90e58503646d9ff8eff3a2ed3b24dbda).
const LIST: &str = include_str!("bip39_english.txt");

/// Word `i` (0..2048) of the list.
fn word(i: u16) -> &'static str {
    LIST.lines()
        .nth(usize::from(i))
        .expect("the embedded list has 2048 words and i < 2048")
}

/// A generated passphrase. `Debug` is redacted; the bytes are wiped on drop.
pub struct Passphrase {
    buf: [u8; MAX_LEN],
    len: u8,
    idx: [u16; WORDS],
}

impl Passphrase {
    /// The passphrase as text (`word-word-...`).
    pub fn as_str(&self) -> &str {
        core::str::from_utf8(self.as_bytes()).expect("built only from the ASCII word list")
    }

    /// The passphrase bytes.
    pub fn as_bytes(&self) -> &[u8] {
        &self.buf[..usize::from(self.len)]
    }

    /// Word `n` (0-based; the confirmation asks for words 3 and 7, i.e. `n` = 2 and 6).
    /// `None` when `n >= 8`.
    pub fn word(&self, n: usize) -> Option<&'static str> {
        self.idx.get(n).map(|&i| word(i))
    }
}

impl fmt::Debug for Passphrase {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Passphrase(<redacted>)")
    }
}

impl Zeroize for Passphrase {
    fn zeroize(&mut self) {
        self.buf.zeroize();
        self.len.zeroize();
        self.idx.zeroize();
    }
}

impl Drop for Passphrase {
    fn drop(&mut self) {
        self.zeroize();
    }
}

impl ZeroizeOnDrop for Passphrase {}

/// Splits 11 bytes into 8 big-endian 11-bit indices.
fn indices(bits: &[u8; 11]) -> [u16; WORDS] {
    let mut out = [0u16; WORDS];
    for (n, o) in out.iter_mut().enumerate() {
        let mut v = 0u16;
        for b in 0..11 {
            let bit = n * 11 + b;
            let set = (bits[bit / 8] >> (7 - bit % 8)) & 1;
            v = (v << 1) | u16::from(set);
        }
        *o = v;
    }
    out
}

fn from_indices(idx: [u16; WORDS]) -> Passphrase {
    let mut p = Passphrase {
        buf: [0; MAX_LEN],
        len: 0,
        idx,
    };
    let mut at = 0;
    for (n, &i) in idx.iter().enumerate() {
        if n > 0 {
            p.buf[at] = b'-';
            at += 1;
        }
        let w = word(i).as_bytes();
        p.buf[at..at + w.len()].copy_from_slice(w);
        at += w.len();
    }
    p.len = at as u8;
    p
}

/// A new passphrase: 8 uniformly drawn BIP39 English words joined with `-`.
pub fn passphrase<R: CryptoRng + ?Sized>(rng: &mut R) -> Passphrase {
    let mut bits = [0u8; 11];
    rng.fill_bytes(&mut bits);
    let p = from_indices(indices(&bits));
    bits.zeroize();
    p
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::test_rng::TestRng;
    use alloc::format;
    use alloc::vec::Vec;
    use sha2::{Digest, Sha256};

    #[test]
    fn list_is_the_bip39_english_list() {
        let words: Vec<&str> = LIST.lines().collect();
        assert_eq!(words.len(), 2048);
        assert!(words.windows(2).all(|w| w[0] < w[1]), "sorted and unique");
        assert!(
            words
                .iter()
                .all(|w| (3..=8).contains(&w.len()) && w.bytes().all(|b| b.is_ascii_lowercase()))
        );
        let h = Sha256::digest(LIST.as_bytes());
        let hex: alloc::string::String = h.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(
            hex,
            "2f5eed53a4727b4bf8880d8f3f199efc90e58503646d9ff8eff3a2ed3b24dbda"
        );
        assert_eq!(word(0), "abandon");
        assert_eq!(word(2047), "zoo");
    }

    #[test]
    fn eleven_bits_per_word() {
        assert_eq!(indices(&[0; 11]), [0; 8]);
        assert_eq!(indices(&[0xFF; 11]), [2047; 8]);
        // 0b00000000_001 | 0b11111111_111 | ... : the first index is 1, the second 2047.
        let mut b = [0u8; 11];
        b[1] = 0b0011_1111;
        b[2] = 0b1111_1100;
        let i = indices(&b);
        assert_eq!(i[0], 1);
        assert_eq!(i[1], 2047);
        assert_eq!(i[2], 0);
        // The last index takes the low 11 bits of the last two bytes... of 88 bits.
        let mut b = [0u8; 11];
        b[10] = 1;
        assert_eq!(indices(&b)[7], 1);
        b[9] = 0b0000_0111;
        assert_eq!(indices(&b)[7], 0b111_0000_0001);
    }

    #[test]
    fn format_and_words() {
        let p = passphrase(&mut TestRng(42));
        let s = p.as_str();
        let parts: Vec<&str> = s.split('-').collect();
        assert_eq!(parts.len(), 8);
        for (n, part) in parts.iter().enumerate() {
            assert_eq!(Some(*part), p.word(n));
            assert!(LIST.lines().any(|w| w == *part));
        }
        assert_eq!(p.word(8), None);
        assert_eq!(s, s.to_lowercase());
        assert_eq!(format!("{p:?}"), "Passphrase(<redacted>)");
        let all_zero = from_indices([0; 8]);
        assert_eq!(
            all_zero.as_str(),
            "abandon-abandon-abandon-abandon-abandon-abandon-abandon-abandon"
        );
        let long = from_indices([2047; 8]);
        assert_eq!(long.as_str(), "zoo-zoo-zoo-zoo-zoo-zoo-zoo-zoo");
    }

    #[test]
    fn longest_fits() {
        let longest = (0..2048u16).max_by_key(|&i| word(i).len()).unwrap();
        let p = from_indices([longest; 8]);
        assert_eq!(p.as_bytes().len(), MAX_LEN);
    }

    #[test]
    fn selection_is_roughly_uniform() {
        let mut rng = TestRng(7);
        let mut counts = [0u32; 2048];
        for _ in 0..4096 {
            let p = passphrase(&mut rng);
            for &i in &p.idx {
                counts[usize::from(i)] += 1;
            }
        }
        // 32768 draws over 2048 words: mean 16. Every word is hit and none is wildly over.
        assert!(counts.iter().all(|&c| c > 0 && c < 48));
    }

    #[test]
    fn zeroize_wipes() {
        let mut p = passphrase(&mut TestRng(1));
        p.zeroize();
        assert!(p.as_bytes().is_empty());
        assert!(p.buf.iter().all(|&b| b == 0));
    }
}
