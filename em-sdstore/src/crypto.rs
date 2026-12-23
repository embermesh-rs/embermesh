//! Sealed 512-byte blocks: `nonce[24] | ciphertext[472] | tag[16]` under XChaCha20-Poly1305.
//!
//! The nonce is drawn from the caller's RNG inside [`seal`] for every block and never reused or
//! cached. An all-zero nonce marks an empty (never written) block, so [`seal`] never emits one.

use chacha20poly1305::aead::AeadInOut;
use chacha20poly1305::{KeyInit, Tag, XChaCha20Poly1305, XNonce};
use rand_core::CryptoRng;
use zeroize::Zeroizing;

/// Bytes in one card block.
pub(crate) const BLOCK: usize = 512;
/// Nonce bytes at the start of a sealed block.
pub(crate) const NONCE: usize = 24;
/// Tag bytes at the end of a sealed block.
pub(crate) const TAG: usize = 16;
/// Plaintext bytes in a sealed block.
pub(crate) const PAYLOAD: usize = BLOCK - NONCE - TAG;

/// A 32-byte key, wiped when dropped.
pub(crate) type Key = Zeroizing<[u8; 32]>;

/// The outcome of opening a block.
// Always matched right where it is returned, never stored; boxing the plaintext would cost an
// allocation per block read.
#[allow(clippy::large_enum_variant)]
pub(crate) enum Opened {
    /// The nonce is all zero: the block was never written.
    Empty,
    /// The block does not authenticate under this key and AD.
    Bad,
    /// The authenticated plaintext.
    Ok(Zeroizing<[u8; PAYLOAD]>),
}

fn cipher(key: &[u8; 32]) -> XChaCha20Poly1305 {
    XChaCha20Poly1305::new(key.into())
}

/// Encrypts `pt` in place with `nonce` and returns the tag.
pub(crate) fn encrypt_detached(
    key: &[u8; 32],
    nonce: &[u8; NONCE],
    ad: &[u8],
    buf: &mut [u8],
) -> [u8; TAG] {
    let tag = cipher(key)
        .encrypt_inout_detached(&XNonce::from(*nonce), ad, buf.into())
        .expect("XChaCha20-Poly1305 encrypts any buffer shorter than 256 GiB");
    tag.into()
}

/// Decrypts `buf` in place if `tag` authenticates it; `false` leaves `buf` unusable.
pub(crate) fn decrypt_detached(
    key: &[u8; 32],
    nonce: &[u8; NONCE],
    ad: &[u8],
    buf: &mut [u8],
    tag: &[u8; TAG],
) -> bool {
    cipher(key)
        .decrypt_inout_detached(&XNonce::from(*nonce), ad, buf.into(), &Tag::from(*tag))
        .is_ok()
}

/// Draws a nonce that is not all zero (the empty-block marker).
pub(crate) fn fresh_nonce<R: CryptoRng + ?Sized>(rng: &mut R) -> [u8; NONCE] {
    let mut nonce = [0u8; NONCE];
    loop {
        rng.fill_bytes(&mut nonce);
        if nonce.iter().any(|&b| b != 0) {
            return nonce;
        }
    }
}

/// Seals `pt` into a full block with a fresh nonce.
pub(crate) fn seal<R: CryptoRng + ?Sized>(
    key: &[u8; 32],
    rng: &mut R,
    ad: &[u8],
    pt: &[u8; PAYLOAD],
) -> [u8; BLOCK] {
    let nonce = fresh_nonce(rng);
    let mut out = [0u8; BLOCK];
    out[..NONCE].copy_from_slice(&nonce);
    out[NONCE..NONCE + PAYLOAD].copy_from_slice(pt);
    let tag = encrypt_detached(key, &nonce, ad, &mut out[NONCE..NONCE + PAYLOAD]);
    out[NONCE + PAYLOAD..].copy_from_slice(&tag);
    out
}

/// Opens a sealed block.
pub(crate) fn open(key: &[u8; 32], ad: &[u8], block: &[u8; BLOCK]) -> Opened {
    let mut nonce = [0u8; NONCE];
    nonce.copy_from_slice(&block[..NONCE]);
    if nonce.iter().all(|&b| b == 0) {
        return Opened::Empty;
    }
    let mut tag = [0u8; TAG];
    tag.copy_from_slice(&block[NONCE + PAYLOAD..]);
    let mut pt = Zeroizing::new([0u8; PAYLOAD]);
    pt.copy_from_slice(&block[NONCE..NONCE + PAYLOAD]);
    if decrypt_detached(key, &nonce, ad, &mut pt[..], &tag) {
        Opened::Ok(pt)
    } else {
        Opened::Bad
    }
}

/// Length of a file-block AD.
pub(crate) const FILE_AD_LEN: usize = 20;

/// The AD of a block of an `.EMB` file:
/// `"EMSDv1" | kind u8 | file_id u32 LE | generation u32 LE | block_index u32 LE | final u8`.
pub(crate) fn file_ad(
    kind: u8,
    file_id: u32,
    generation: u32,
    index: u32,
    last: bool,
) -> [u8; FILE_AD_LEN] {
    let mut ad = [0u8; FILE_AD_LEN];
    ad[..6].copy_from_slice(b"EMSDv1");
    ad[6] = kind;
    ad[7..11].copy_from_slice(&file_id.to_le_bytes());
    ad[11..15].copy_from_slice(&generation.to_le_bytes());
    ad[15..19].copy_from_slice(&index.to_le_bytes());
    ad[19] = u8::from(last);
    ad
}

/// The block kind of app data in the AD (1 to 3 are the kinds of `.EMB` files).
const KIND_APP_DATA: u8 = 4;
/// Length of an app data AD.
pub(crate) const APP_AD_LEN: usize = 48;

/// What all blocks of one save of an app's data have in common.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct AppSave {
    /// The app the caller asked for, NUL padded; never read from the card.
    pub id: [u8; 8],
    pub generation: u64,
    /// Bytes in the table.
    pub len: u32,
    /// Random, new for every save.
    pub save_id: [u8; 16],
}

/// The AD of a block of an app data file:
/// `"EMSDv1" | kind u8 = 4 | id[8] | generation u64 LE | len u32 LE | save_id[16] | index u32 LE |
/// final u8`.
pub(crate) fn app_ad(s: &AppSave, index: u32, last: bool) -> [u8; APP_AD_LEN] {
    let mut ad = [0u8; APP_AD_LEN];
    ad[..6].copy_from_slice(b"EMSDv1");
    ad[6] = KIND_APP_DATA;
    ad[7..15].copy_from_slice(&s.id);
    ad[15..23].copy_from_slice(&s.generation.to_le_bytes());
    ad[23..27].copy_from_slice(&s.len.to_le_bytes());
    ad[27..43].copy_from_slice(&s.save_id);
    ad[43..47].copy_from_slice(&index.to_le_bytes());
    ad[47] = u8::from(last);
    ad
}

#[cfg(test)]
pub(crate) mod test_rng {
    use core::convert::Infallible;

    /// A deterministic xorshift RNG for tests (not for keys).
    pub(crate) struct TestRng(pub u64);

    impl rand_core::TryRng for TestRng {
        type Error = Infallible;
        fn try_next_u32(&mut self) -> Result<u32, Infallible> {
            self.try_next_u64().map(|v| (v >> 32) as u32)
        }
        fn try_next_u64(&mut self) -> Result<u64, Infallible> {
            let mut x = self.0;
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            self.0 = x;
            Ok(x)
        }
        fn try_fill_bytes(&mut self, dst: &mut [u8]) -> Result<(), Infallible> {
            for chunk in dst.chunks_mut(8) {
                let v = self.try_next_u64()?.to_le_bytes();
                chunk.copy_from_slice(&v[..chunk.len()]);
            }
            Ok(())
        }
    }
    impl rand_core::TryCryptoRng for TestRng {}
}

#[cfg(test)]
mod tests {
    use super::test_rng::TestRng;
    use super::*;

    #[test]
    fn seal_open_roundtrip_and_fresh_nonces() {
        let key = [7u8; 32];
        let mut rng = TestRng(1);
        let pt = [0x55u8; PAYLOAD];
        let ad = file_ad(1, 2, 3, 4, false);
        let a = seal(&key, &mut rng, &ad, &pt);
        let b = seal(&key, &mut rng, &ad, &pt);
        assert_ne!(a[..NONCE], b[..NONCE]);
        assert_ne!(a, b);
        match open(&key, &ad, &a) {
            Opened::Ok(p) => assert_eq!(*p, pt),
            _ => panic!("must open"),
        }
    }

    #[test]
    fn wrong_ad_key_or_bits_fail() {
        let key = [7u8; 32];
        let mut rng = TestRng(2);
        let pt = [1u8; PAYLOAD];
        let ad = file_ad(1, 2, 3, 4, false);
        let blk = seal(&key, &mut rng, &ad, &pt);
        assert!(matches!(open(&[8u8; 32], &ad, &blk), Opened::Bad));
        for other in [
            file_ad(2, 2, 3, 4, false),
            file_ad(1, 3, 3, 4, false),
            file_ad(1, 2, 4, 4, false),
            file_ad(1, 2, 3, 5, false),
            file_ad(1, 2, 3, 4, true),
        ] {
            assert!(matches!(open(&key, &other, &blk), Opened::Bad));
        }
        for i in [0, 23, 24, 300, 495, 496, 511] {
            let mut b = blk;
            b[i] ^= 1;
            assert!(
                matches!(open(&key, &ad, &b), Opened::Bad),
                "bit flip at {i}"
            );
        }
        assert!(matches!(open(&key, &ad, &[0u8; BLOCK]), Opened::Empty));
    }

    #[test]
    fn the_app_data_ad_has_every_field_in_its_place() {
        let s = AppSave {
            id: *b"SNAKE\0\0\0",
            generation: 0x1122_3344_5566_7788,
            len: 0x0001_0000,
            save_id: *b"0123456789abcdef",
        };
        assert_eq!(
            &app_ad(&s, 0x0A0B_0C0D, true),
            b"EMSDv1\x04SNAKE\0\0\0\x88\x77\x66\x55\x44\x33\x22\x11\0\0\x01\0\
              0123456789abcdef\x0D\x0C\x0B\x0A\x01"
        );
        assert_eq!(app_ad(&s, 1, false)[47], 0);
    }

    #[test]
    fn zero_nonce_is_never_drawn() {
        struct Zeros(u32);
        impl rand_core::TryRng for Zeros {
            type Error = core::convert::Infallible;
            fn try_next_u32(&mut self) -> Result<u32, Self::Error> {
                Ok(0)
            }
            fn try_next_u64(&mut self) -> Result<u64, Self::Error> {
                Ok(0)
            }
            fn try_fill_bytes(&mut self, dst: &mut [u8]) -> Result<(), Self::Error> {
                self.0 += 1;
                let v = if self.0 > 2 { 9 } else { 0 };
                dst.fill(v);
                Ok(())
            }
        }
        impl rand_core::TryCryptoRng for Zeros {}
        let n = fresh_nonce(&mut Zeros(0));
        assert_eq!(n, [9u8; NONCE]);
    }
}
