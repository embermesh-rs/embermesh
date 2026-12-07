//! The signature of a release's `manifest.json`: the one place that knows the domain string,
//! the `.sig` text format and how a signature is checked.
//!
//! The signature covers [`DOMAIN`] followed by the exact bytes of the manifest, so no canonical
//! JSON is needed. `<file>.sig` holds the 64 signature bytes as exactly 128 lowercase hex digits
//! and at most one final newline. `cargo xtask sign-manifest` and `verify-manifest` and the web
//! flasher (`em-web`) all go through this crate.

#![forbid(unsafe_code)]

use std::collections::TryReserveError;
use std::fmt;

use ed25519_dalek::{Signature, VerifyingKey};

/// Prefix of every signed message; a manifest signature cannot be replayed as anything else.
pub const DOMAIN: &[u8] = b"EMBERMESH-MANIFEST-1\0";
/// The largest manifest anyone reads or signs.
pub const MAX_MANIFEST: usize = 16 * 1024 * 1024;

/// Why a signature check failed.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum VerifyError {
    /// The public key is not a usable (on-curve, non-weak) Ed25519 key.
    BadKey,
    /// The signature does not match the manifest under the key.
    Mismatch,
    /// The message buffer could not be allocated.
    NoMemory,
}

impl fmt::Display for VerifyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            VerifyError::BadKey => "the public key is not a valid Ed25519 key",
            VerifyError::Mismatch => "the manifest signature does not match",
            VerifyError::NoMemory => "out of memory",
        })
    }
}

impl std::error::Error for VerifyError {}

/// The `.sig` text is not 128 lowercase hex digits with an optional final newline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SigFormatError;

impl fmt::Display for SigFormatError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the .sig is not 128 lowercase hex digits and an optional newline")
    }
}

impl std::error::Error for SigFormatError {}

/// The bytes that are signed: [`DOMAIN`] followed by `manifest`.
///
/// # Errors
///
/// The buffer cannot be allocated.
pub fn message(manifest: &[u8]) -> Result<Vec<u8>, TryReserveError> {
    let mut msg = Vec::new();
    msg.try_reserve_exact(DOMAIN.len() + manifest.len())?;
    msg.extend_from_slice(DOMAIN);
    msg.extend_from_slice(manifest);
    Ok(msg)
}

/// `N` bytes from `2 * N` lowercase hex digits (uppercase is not accepted).
pub fn from_hex_lower<const N: usize>(text: &[u8]) -> Option<[u8; N]> {
    if text.len() != 2 * N {
        return None;
    }
    let nib = |c: u8| match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        _ => None,
    };
    let mut out = [0u8; N];
    for (b, pair) in out.iter_mut().zip(text.as_chunks::<2>().0) {
        *b = (nib(pair[0])? << 4) | nib(pair[1])?;
    }
    Some(out)
}

/// The signature in the contents of a `.sig` file: exactly 128 lowercase hex digits and at most
/// one final newline (no CR, no spaces, no second newline).
///
/// # Errors
///
/// [`SigFormatError`] for anything else.
pub fn parse_sig(text: &[u8]) -> Result<[u8; 64], SigFormatError> {
    let digits = text.strip_suffix(b"\n").unwrap_or(text);
    from_hex_lower::<64>(digits).ok_or(SigFormatError)
}

/// Checks that `sig` is `pubkey`'s signature of `manifest` under [`DOMAIN`]. The key must be a
/// non-weak Ed25519 key and the check is `verify_strict`.
///
/// # Errors
///
/// [`VerifyError`]: a bad key, a signature that does not match, or no memory.
pub fn verify(pubkey: &[u8; 32], manifest: &[u8], sig: &[u8; 64]) -> Result<(), VerifyError> {
    let key = VerifyingKey::from_bytes(pubkey)
        .ok()
        .filter(|k| !k.is_weak())
        .ok_or(VerifyError::BadKey)?;
    let msg = message(manifest).map_err(|_| VerifyError::NoMemory)?;
    key.verify_strict(&msg, &Signature::from_bytes(sig))
        .map_err(|_| VerifyError::Mismatch)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};

    fn key(seed: u8) -> SigningKey {
        SigningKey::from_bytes(&[seed; 32])
    }

    fn sign(k: &SigningKey, m: &[u8]) -> [u8; 64] {
        k.sign(&message(m).unwrap()).to_bytes()
    }

    #[test]
    fn signs_and_verifies_with_the_domain() {
        let k = key(1);
        let pk = k.verifying_key().to_bytes();
        let sig = sign(&k, b"{}");
        assert_eq!(verify(&pk, b"{}", &sig), Ok(()));
        assert_eq!(verify(&pk, b"{ }", &sig), Err(VerifyError::Mismatch));
        // A signature over the bare bytes (no domain) is not a manifest signature.
        let bare = k.sign(b"{}").to_bytes();
        assert_eq!(verify(&pk, b"{}", &bare), Err(VerifyError::Mismatch));
        let other = key(2).verifying_key().to_bytes();
        assert_eq!(verify(&other, b"{}", &sig), Err(VerifyError::Mismatch));
        assert!(message(b"x").unwrap().starts_with(DOMAIN));
    }

    #[test]
    fn weak_and_off_curve_keys_are_bad() {
        let sig = [0u8; 64];
        // The identity point and a point of small order are weak keys.
        let mut identity = [0u8; 32];
        identity[0] = 1;
        assert_eq!(verify(&identity, b"m", &sig), Err(VerifyError::BadKey));
        assert_eq!(verify(&[0; 32], b"m", &sig), Err(VerifyError::BadKey));
        // Whatever else a key is, it never verifies.
        assert!(verify(&[0xFF; 32], b"m", &sig).is_err());
    }

    #[test]
    fn sig_text_is_strict() {
        let hex: String = (0..64).map(|i| format!("{:02x}", i * 3)).collect();
        let want: [u8; 64] = core::array::from_fn(|i| (i * 3) as u8);
        assert_eq!(parse_sig(hex.as_bytes()), Ok(want));
        assert_eq!(parse_sig(format!("{hex}\n").as_bytes()), Ok(want));
        for bad in [
            format!("{hex}\n\n"),
            format!("{hex}\r\n"),
            format!(" {hex}"),
            format!("{hex} "),
            hex.to_uppercase(),
            hex[..127].to_owned(),
            format!("{hex}0"),
            format!("{}g", &hex[..127]),
            "\n".to_owned(),
            String::new(),
        ] {
            assert_eq!(parse_sig(bad.as_bytes()), Err(SigFormatError), "{bad:?}");
        }
        assert_eq!(parse_sig("é".repeat(64).as_bytes()), Err(SigFormatError));
    }
}
