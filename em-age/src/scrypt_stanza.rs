//! The scrypt recipient stanza: `-> scrypt <salt> <logN>` with the wrapped file key as body.

use alloc::vec::Vec;

use chacha20poly1305::aead::{AeadInOut, KeyInit};
use chacha20poly1305::{ChaCha20Poly1305, Nonce, Tag};
use zeroize::Zeroizing;

use crate::AgeError;
use crate::base64;
use crate::header::{FILE_KEY_LEN, FileKey, Stanza};

/// The stanza type.
pub(crate) const TYPE: &[u8] = b"scrypt";
/// The scrypt salt is this label followed by the stanza's 16-byte salt.
const SALT_LABEL: &[u8] = b"age-encryption.org/v1/scrypt";
/// Bytes of the stanza's random salt.
pub(crate) const SALT_LEN: usize = 16;
/// Bytes of the stanza body: the file key and its tag.
pub(crate) const BODY_LEN: usize = FILE_KEY_LEN + 16;
/// scrypt `r`; age fixes it, with `p` = 1.
const R: u32 = 8;

/// Derives the 32-byte wrap key from the passphrase.
///
/// Before scrypt runs, this tries to reserve its working memory (128 * r * 2^logN bytes) and
/// releases it again, so an allocator that cannot provide it gives [`AgeError::Memory`] instead
/// of an allocation failure inside scrypt. The check is best effort: memory freed here may be
/// taken by someone else before scrypt asks for it.
pub(crate) fn wrap_key(
    pass: &[u8],
    salt: &[u8; SALT_LEN],
    log_n: u8,
) -> Result<Zeroizing<[u8; 32]>, AgeError> {
    let params = scrypt::Params::new(log_n, R, 1).map_err(|_| AgeError::WorkFactor)?;
    let need = 1usize
        .checked_shl(u32::from(log_n))
        .and_then(|n| n.checked_mul(128 * R as usize))
        .ok_or(AgeError::Memory)?;
    let mut probe: Vec<u8> = Vec::new();
    probe
        .try_reserve_exact(need)
        .map_err(|_| AgeError::Memory)?;
    drop(probe);

    let mut full_salt = [0u8; SALT_LABEL.len() + SALT_LEN];
    full_salt[..SALT_LABEL.len()].copy_from_slice(SALT_LABEL);
    full_salt[SALT_LABEL.len()..].copy_from_slice(salt);
    let mut key = Zeroizing::new([0u8; 32]);
    scrypt::scrypt(pass, &full_salt, &params, key.as_mut())
        .expect("32 bytes is a valid scrypt output length");
    Ok(key)
}

/// Encrypts the file key under the wrap key with a zero nonce.
pub(crate) fn seal_file_key(wrap_key: &[u8; 32], file_key: &[u8; FILE_KEY_LEN]) -> [u8; BODY_LEN] {
    let mut body = [0u8; BODY_LEN];
    body[..FILE_KEY_LEN].copy_from_slice(file_key);
    let tag = ChaCha20Poly1305::new(&(*wrap_key).into())
        .encrypt_inout_detached(&Nonce::default(), &[], (&mut body[..FILE_KEY_LEN]).into())
        .expect("a 16-byte message is within ChaCha20-Poly1305 limits");
    body[FILE_KEY_LEN..].copy_from_slice(&tag);
    body
}

/// Parses a decimal work factor: digits only, no sign, no leading zero, not zero.
///
/// A syntax error is [`AgeError::Format`]; a valid number above `max_log_n` is
/// [`AgeError::WorkFactor`].
fn parse_log_n(arg: &[u8], max_log_n: u8) -> Result<u8, AgeError> {
    if arg.is_empty() || arg[0] == b'0' || !arg.iter().all(u8::is_ascii_digit) {
        return Err(AgeError::Format);
    }
    let mut v: u32 = 0;
    for &d in arg {
        v = v * 10 + u32::from(d - b'0');
        if v > u32::from(max_log_n) {
            return Err(AgeError::WorkFactor);
        }
    }
    u8::try_from(v).map_err(|_| AgeError::WorkFactor)
}

/// Finds the scrypt stanza and unwraps the file key with the passphrase.
///
/// The scrypt stanza must be the only stanza; anything else is [`AgeError::Format`], as is a
/// header without one. The work factor is checked against `max_log_n` before scrypt runs or
/// allocates. A wrong passphrase (or a wrong work factor or a damaged body) is
/// [`AgeError::BadPassphrase`].
pub(crate) fn unwrap(
    stanzas: &[Stanza<'_>],
    pass: &[u8],
    max_log_n: u8,
) -> Result<FileKey, AgeError> {
    let [stanza] = stanzas else {
        return Err(AgeError::Format);
    };
    let [ty, salt, log_n] = stanza.args[..] else {
        return Err(AgeError::Format);
    };
    if ty != TYPE {
        return Err(AgeError::Format);
    }
    let salt = base64::decode_exact::<SALT_LEN>(salt).ok_or(AgeError::Format)?;
    let log_n = parse_log_n(log_n, max_log_n)?;
    let body: &[u8; BODY_LEN] = stanza.body[..].try_into().map_err(|_| AgeError::Format)?;

    let wrap_key = wrap_key(pass, &salt, log_n)?;
    let mut file_key: FileKey = Zeroizing::new([0u8; FILE_KEY_LEN]);
    file_key.copy_from_slice(&body[..FILE_KEY_LEN]);
    let tag = Tag::try_from(&body[FILE_KEY_LEN..]).map_err(|_| AgeError::Format)?;
    ChaCha20Poly1305::new(&(*wrap_key).into())
        .decrypt_inout_detached(&Nonce::default(), &[], (&mut file_key[..]).into(), &tag)
        .map_err(|_| AgeError::BadPassphrase)?;
    Ok(file_key)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_n_syntax() {
        assert_eq!(parse_log_n(b"10", 18), Ok(10));
        assert_eq!(parse_log_n(b"1", 18), Ok(1));
        assert_eq!(parse_log_n(b"18", 18), Ok(18));
        assert_eq!(parse_log_n(b"19", 18), Err(AgeError::WorkFactor));
        assert_eq!(
            parse_log_n(b"99999999999999999999", 18),
            Err(AgeError::WorkFactor)
        );
        for bad in [
            &b""[..],
            b"0",
            b"010",
            b"+10",
            b"-1",
            b"0x10",
            b"1a",
            b"a1",
            b" 1",
        ] {
            assert_eq!(parse_log_n(bad, 18), Err(AgeError::Format), "{bad:?}");
        }
        assert_eq!(parse_log_n(b"255", 255), Ok(255));
        assert_eq!(parse_log_n(b"256", 255), Err(AgeError::WorkFactor));
    }

    #[test]
    fn huge_log_n_is_refused_without_running() {
        // Within the caller's limit but impossible: scrypt's parameter check or the memory
        // probe refuses it.
        let r = wrap_key(b"x", &[0; SALT_LEN], 200);
        assert_eq!(r.unwrap_err(), AgeError::WorkFactor);
        let r = wrap_key(b"x", &[0; SALT_LEN], 40);
        assert!(
            matches!(r, Err(AgeError::WorkFactor | AgeError::Memory)),
            "{r:?}"
        );
    }
}
