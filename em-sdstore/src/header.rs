//! The plaintext folder header (`HEADER` and its copy `HEADER.BAK`), 132 bytes:
//!
//! ```text
//! 0   "EMSD"          4   ver u8 = 1     5   reserved[3]
//! 8   salt[32]        40  card_id[16]    56  created u32 LE (always 0)
//! 60  dek_nonce[24]   84  dek_ct[32]     116 dek_tag[16]
//! ```
//!
//! The DEK is wrapped with XChaCha20-Poly1305 under the KEK; the AD is every byte before
//! `dek_nonce` (0..60), so no header field can change without the unwrap failing.

use rand_core::CryptoRng;
use zeroize::Zeroizing;

use crate::crypto::{self, Key};
use crate::keys;

/// Length of the header file.
pub(crate) const HEADER_LEN: usize = 132;
const MAGIC: &[u8; 4] = b"EMSD";
const VERSION: u8 = 1;
const AD_END: usize = 60;
const SALT: usize = 8;
const CARD_ID: usize = 40;
const DEK_NONCE: usize = 60;
const DEK_CT: usize = 84;
const DEK_TAG: usize = 116;

/// What an authenticated header yields.
pub(crate) struct Unwrapped {
    /// The data-encryption key.
    pub dek: Key,
    /// The random id of this folder (names the rollback-counter entry).
    pub card_id: [u8; 16],
}

/// Builds a new header with a fresh salt, card id and DEK.
pub(crate) fn create<R: CryptoRng + ?Sized>(
    root: &[u8; 32],
    rng: &mut R,
) -> ([u8; HEADER_LEN], Unwrapped) {
    let mut h = [0u8; HEADER_LEN];
    h[..4].copy_from_slice(MAGIC);
    h[4] = VERSION;
    let mut salt = [0u8; 32];
    rng.fill_bytes(&mut salt);
    h[SALT..SALT + 32].copy_from_slice(&salt);
    let mut card_id = [0u8; 16];
    rng.fill_bytes(&mut card_id);
    h[CARD_ID..CARD_ID + 16].copy_from_slice(&card_id);
    let mut dek = Zeroizing::new([0u8; 32]);
    rng.fill_bytes(&mut dek[..]);
    let nonce = crypto::fresh_nonce(rng);
    h[DEK_NONCE..DEK_CT].copy_from_slice(&nonce);
    let kek = keys::kek(root, &salt);
    let mut ct = Zeroizing::new(*dek);
    let tag = crypto::encrypt_detached(&kek, &nonce, &h[..AD_END], &mut ct[..]);
    h[DEK_CT..DEK_TAG].copy_from_slice(&ct[..]);
    h[DEK_TAG..].copy_from_slice(&tag);
    (h, Unwrapped { dek, card_id })
}

/// Parses and authenticates a header. `None` for any wrong length, magic, version or a DEK
/// that does not unwrap under the KEK of `root`.
pub(crate) fn unwrap(root: &[u8; 32], h: &[u8]) -> Option<Unwrapped> {
    if h.len() != HEADER_LEN || &h[..4] != MAGIC || h[4] != VERSION {
        return None;
    }
    let mut salt = [0u8; 32];
    salt.copy_from_slice(&h[SALT..SALT + 32]);
    let mut nonce = [0u8; crypto::NONCE];
    nonce.copy_from_slice(&h[DEK_NONCE..DEK_CT]);
    let mut tag = [0u8; crypto::TAG];
    tag.copy_from_slice(&h[DEK_TAG..]);
    let mut dek = Zeroizing::new([0u8; 32]);
    dek.copy_from_slice(&h[DEK_CT..DEK_TAG]);
    let kek = keys::kek(root, &salt);
    if !crypto::decrypt_detached(&kek, &nonce, &h[..AD_END], &mut dek[..], &tag) {
        return None;
    }
    let mut card_id = [0u8; 16];
    card_id.copy_from_slice(&h[CARD_ID..CARD_ID + 16]);
    Some(Unwrapped { dek, card_id })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::test_rng::TestRng;

    #[test]
    fn roundtrip() {
        let root = [1u8; 32];
        let (h, u) = create(&root, &mut TestRng(5));
        let back = unwrap(&root, &h).expect("own header unwraps");
        assert_eq!(*back.dek, *u.dek);
        assert_eq!(back.card_id, u.card_id);
        assert_eq!(&h[56..60], &[0, 0, 0, 0], "created is always 0");
    }

    #[test]
    fn every_byte_is_covered() {
        let root = [1u8; 32];
        let (h, _) = create(&root, &mut TestRng(6));
        for i in 0..HEADER_LEN {
            let mut b = h;
            b[i] ^= 0x01;
            assert!(unwrap(&root, &b).is_none(), "byte {i} not covered");
        }
    }

    #[test]
    fn wrong_root_or_length_fails() {
        let (h, _) = create(&[1u8; 32], &mut TestRng(7));
        assert!(unwrap(&[2u8; 32], &h).is_none());
        assert!(unwrap(&[1u8; 32], &h[..131]).is_none());
        let mut long = h.to_vec();
        long.push(0);
        assert!(unwrap(&[1u8; 32], &long).is_none());
    }

    #[test]
    fn arbitrary_bytes_never_panic() {
        let root = [1u8; 32];
        let (good, _) = create(&root, &mut TestRng(8));
        let mut rng = TestRng(99);
        let mut buf = [0u8; 200];
        for n in 0..5000usize {
            use rand_core::Rng;
            rng.fill_bytes(&mut buf);
            let len = n % 200;
            assert!(unwrap(&root, &buf[..len]).is_none());
            // Mutations of a valid header with a valid magic and version.
            let mut m = good;
            m[8 + (n * 7) % 124] ^= buf[1] | 1;
            assert!(unwrap(&root, &m).is_none());
        }
    }
}
