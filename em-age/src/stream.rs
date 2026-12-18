//! The STREAM payload: 64 KiB chunks of ChaCha20-Poly1305 under the payload key.

use chacha20poly1305::aead::{AeadInOut, KeyInit};
use chacha20poly1305::{ChaCha20Poly1305, Nonce, Tag};

use crate::AgeError;
use crate::header::{FILE_KEY_LEN, derive};

/// Plaintext bytes in every chunk but the last.
pub const CHUNK_SIZE: usize = 64 * 1024;
/// Bytes of the Poly1305 tag after each chunk.
pub(crate) const TAG_LEN: usize = 16;
/// Ciphertext bytes of a full chunk.
pub(crate) const FULL_CHUNK: usize = CHUNK_SIZE + TAG_LEN;
/// Bytes of the random payload nonce between the header and the first chunk.
pub(crate) const PAYLOAD_NONCE_LEN: usize = 16;

/// The chunk nonce: an 11-byte big-endian chunk counter, then 1 on the last chunk, else 0.
fn chunk_nonce(counter: u64, last: bool) -> Nonce {
    let mut n = [0u8; 12];
    // The counter's top 3 bytes stay zero: a u64 cannot reach them.
    n[3..11].copy_from_slice(&counter.to_be_bytes());
    n[11] = u8::from(last);
    Nonce::from(n)
}

/// The payload cipher and the next chunk counter.
pub(crate) struct Stream {
    aead: ChaCha20Poly1305,
    counter: u64,
}

impl core::fmt::Debug for Stream {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Stream")
            .field("counter", &self.counter)
            .finish_non_exhaustive()
    }
}

impl Stream {
    /// The payload key is HKDF-SHA-256(ikm = file key, salt = payload nonce, info = "payload").
    pub(crate) fn new(
        file_key: &[u8; FILE_KEY_LEN],
        payload_nonce: &[u8; PAYLOAD_NONCE_LEN],
    ) -> Self {
        let key = derive(file_key, payload_nonce, b"payload");
        Self {
            aead: ChaCha20Poly1305::new(&(*key).into()),
            counter: 0,
        }
    }

    /// Advances the counter. 2^64 chunks (2^80 bytes) cannot occur; it fails rather than wraps.
    fn advance(&mut self) -> Result<u64, AgeError> {
        let c = self.counter;
        self.counter = c.checked_add(1).ok_or(AgeError::Format)?;
        Ok(c)
    }

    /// Encrypts the next chunk in place and returns its tag.
    pub(crate) fn seal(&mut self, chunk: &mut [u8], last: bool) -> Result<[u8; TAG_LEN], AgeError> {
        let nonce = chunk_nonce(self.advance()?, last);
        let tag = self
            .aead
            .encrypt_inout_detached(&nonce, &[], chunk.into())
            .map_err(|_| AgeError::Format)?;
        Ok(tag.into())
    }

    /// Decrypts the next chunk in place after checking `tag`. A bad tag is
    /// [`AgeError::Corrupt`]; the chunk is then left as ciphertext.
    pub(crate) fn open(
        &mut self,
        chunk: &mut [u8],
        tag: &[u8; TAG_LEN],
        last: bool,
    ) -> Result<(), AgeError> {
        let nonce = chunk_nonce(self.advance()?, last);
        self.aead
            .decrypt_inout_detached(&nonce, &[], chunk.into(), &Tag::from(*tag))
            .map_err(|_| AgeError::Corrupt)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nonce_layout() {
        assert_eq!(chunk_nonce(0, false).as_slice(), [0u8; 12]);
        let n = chunk_nonce(0x0102_0304_0506_0708, true);
        assert_eq!(n.as_slice(), [0, 0, 0, 1, 2, 3, 4, 5, 6, 7, 8, 1]);
    }

    #[test]
    fn seal_open_and_flag_binding() {
        let fk = [1u8; FILE_KEY_LEN];
        let pn = [2u8; PAYLOAD_NONCE_LEN];
        let mut data = *b"hello";
        let tag = Stream::new(&fk, &pn).seal(&mut data, true).expect("seal");
        let ct = data;
        assert_eq!(
            Stream::new(&fk, &pn).open(&mut data, &tag, false),
            Err(AgeError::Corrupt)
        );
        assert_eq!(data, ct, "a failed open leaves the ciphertext");
        assert_eq!(Stream::new(&fk, &pn).open(&mut data, &tag, true), Ok(()));
        assert_eq!(&data, b"hello");
    }
}
