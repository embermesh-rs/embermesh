//! Key derivation. The root key is `HKDF-Extract(salt = "embermesh/sd/v1", ikm = all 64 bytes of
//! the stored private key)`, done by the role; this crate only runs HKDF-Expand (SHA-256).
//!
//! - folder id: `Expand(root, "embermesh/sd/v1/dir-id", 4)`
//! - KEK: `Expand(root, "embermesh/sd/v1/kek" || header salt, 32)`
//! - file key: `Expand(dek, "embermesh/sd/v1/file" || file_id u32 LE || generation u32 LE, 32)`
//! - manifest key: `Expand(dek, "embermesh/sd/v1/manifest", 32)`

use hkdf::Hkdf;
use sha2::Sha256;
use zeroize::Zeroizing;

use crate::crypto::Key;

fn expand(prk: &[u8; 32], info: &[&[u8]], out: &mut [u8]) {
    Hkdf::<Sha256>::from_prk(prk)
        .expect("a 32-byte PRK is the SHA-256 output length")
        .expand_multi_info(info, out)
        .expect("outputs here are at most 32 bytes, far below 255 * 32");
}

/// The 4-byte folder id.
pub(crate) fn dir_id(root: &[u8; 32]) -> [u8; 4] {
    let mut out = [0u8; 4];
    expand(root, &[b"embermesh/sd/v1/dir-id"], &mut out);
    out
}

/// The key-encryption key for the header with `salt`.
pub(crate) fn kek(root: &[u8; 32], salt: &[u8; 32]) -> Key {
    let mut out = Zeroizing::new([0u8; 32]);
    expand(root, &[b"embermesh/sd/v1/kek", salt], &mut out[..]);
    out
}

/// The key of file `file_id` at `generation` (the segment number for journal segments).
pub(crate) fn file_key(dek: &[u8; 32], file_id: u32, generation: u32) -> Key {
    let mut out = Zeroizing::new([0u8; 32]);
    expand(
        dek,
        &[
            b"embermesh/sd/v1/file",
            &file_id.to_le_bytes(),
            &generation.to_le_bytes(),
        ],
        &mut out[..],
    );
    out
}

/// The manifest key.
pub(crate) fn manifest_key(dek: &[u8; 32]) -> Key {
    let mut out = Zeroizing::new([0u8; 32]);
    expand(dek, &[b"embermesh/sd/v1/manifest"], &mut out[..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn derivations_are_separated() {
        let root = [3u8; 32];
        let dek = [4u8; 32];
        let a = file_key(&dek, 1, 2);
        assert_ne!(*a, *file_key(&dek, 2, 1));
        assert_ne!(*a, *file_key(&dek, 1, 3));
        assert_ne!(*a, *manifest_key(&dek));
        assert_ne!(*kek(&root, &[0; 32]), *kek(&root, &[1; 32]));
        assert_ne!(dir_id(&root), dir_id(&[5u8; 32]));
    }

    #[test]
    fn dir_id_matches_rfc5869_expand() {
        // HKDF-Expand with one block: T(1) = HMAC(prk, info || 0x01); the id is its first 4 bytes.
        use hmac::{KeyInit, Mac};
        let root = [9u8; 32];
        let mut mac = <hmac::Hmac<Sha256> as KeyInit>::new_from_slice(&root).unwrap();
        mac.update(b"embermesh/sd/v1/dir-id\x01");
        let t = mac.finalize().into_bytes();
        assert_eq!(dir_id(&root), t[..4]);
    }
}
