//! The decoder: a whole file in memory to its plaintext.

use alloc::vec::Vec;

use zeroize::Zeroizing;

use crate::AgeError;
use crate::header::{self, FILE_KEY_LEN, Header};
use crate::scrypt_stanza;
use crate::stream::{FULL_CHUNK, PAYLOAD_NONCE_LEN, Stream, TAG_LEN};

/// Decrypts an age file encrypted to a passphrase.
///
/// The header must hold exactly one stanza, a scrypt stanza, with a work factor of at most
/// `max_log_n` ([`DEFAULT_MAX_LOG_N`](crate::DEFAULT_MAX_LOG_N) is 18, which needs 256 MiB);
/// this is checked before scrypt allocates anything. The header MAC is checked (in constant
/// time) before any payload is touched, and the plaintext is returned only when every chunk,
/// including a final chunk marked as last, has authenticated. On any error, nothing is released
/// and the partial plaintext is wiped.
///
/// ASCII-armored files are not supported.
///
/// # Errors
///
/// - [`AgeError::Format`]: not a valid age v1 file, or not one with a sole scrypt stanza.
/// - [`AgeError::WorkFactor`]: the work factor is above `max_log_n`, or impossible.
/// - [`AgeError::BadPassphrase`]: the passphrase does not unwrap the file key.
/// - [`AgeError::Corrupt`]: the header MAC or a payload chunk does not authenticate, or the
///   payload is truncated, has no last chunk, or has data after it.
/// - [`AgeError::Memory`]: no memory for scrypt or the plaintext.
pub fn decrypt(file: &[u8], pass: &[u8], max_log_n: u8) -> Result<Zeroizing<Vec<u8>>, AgeError> {
    let header = header::parse(file)?;
    // The nonce must be there before the (slow) key derivation.
    payload_nonce(&header)?;
    let file_key = scrypt_stanza::unwrap(&header.stanzas, pass, max_log_n)?;
    decrypt_with_file_key(&header, &file_key)
}

/// The payload nonce right after the header. Missing or short is [`AgeError::Format`].
fn payload_nonce<'a>(
    header: &Header<'a>,
) -> Result<(&'a [u8; PAYLOAD_NONCE_LEN], &'a [u8]), AgeError> {
    let (nonce, chunks) = header
        .rest
        .split_first_chunk::<PAYLOAD_NONCE_LEN>()
        .ok_or(AgeError::Format)?;
    Ok((nonce, chunks))
}

/// Checks the header MAC and decrypts the payload with an unwrapped file key.
pub(crate) fn decrypt_with_file_key(
    header: &Header<'_>,
    file_key: &[u8; FILE_KEY_LEN],
) -> Result<Zeroizing<Vec<u8>>, AgeError> {
    header::verify_mac(file_key, header)?;
    let (nonce, payload) = payload_nonce(header)?;

    // Chunk layout from the length alone: every chunk but the last is full, and the last holds
    // at least a tag, and more than a tag unless it is the only chunk.
    if payload.is_empty() {
        return Err(AgeError::Corrupt);
    }
    let chunks = payload.len().div_ceil(FULL_CHUNK);
    let last_len = payload.len() - (chunks - 1) * FULL_CHUNK;
    if last_len < TAG_LEN || (chunks > 1 && last_len == TAG_LEN) {
        return Err(AgeError::Corrupt);
    }
    let plain_len = payload.len() - chunks * TAG_LEN;

    let mut out = Zeroizing::new(Vec::new());
    out.try_reserve_exact(plain_len)
        .map_err(|_| AgeError::Memory)?;
    let mut stream = Stream::new(file_key, nonce);
    for (i, chunk) in payload.chunks(FULL_CHUNK).enumerate() {
        let (ct, tag) = chunk
            .split_last_chunk::<TAG_LEN>()
            .ok_or(AgeError::Corrupt)?;
        let start = out.len();
        out.extend_from_slice(ct);
        // A full chunk at the end must carry the last flag; one that authenticates only as
        // not-last means the real last chunk is missing, and fails here.
        stream.open(&mut out[start..], tag, i + 1 == chunks)?;
    }
    Ok(out)
}
