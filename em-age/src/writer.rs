//! The streaming writer.

use alloc::vec::Vec;

use rand_core::CryptoRng;
use zeroize::Zeroizing;

use crate::AgeError;
use crate::base64;
use crate::header::{self, FILE_KEY_LEN, MAC_LEN};
use crate::scrypt_stanza::{self, BODY_LEN, SALT_LEN};
use crate::stream::{CHUNK_SIZE, PAYLOAD_NONCE_LEN, Stream, TAG_LEN};

/// The work factor the writer accepts at most: the age CLI's default decryption limit, so that
/// `age -d` opens every file this writer makes.
pub const MAX_WRITE_LOG_N: u8 = 22;

/// Header plus payload nonce: 22 + 10 + 22 + 1 + 2 + 1 + 43 + 1 + 3 + 1 + 43 + 1 + 16 = 166.
const HEAD_CAP: usize = 192;

/// Writes one age file encrypted to a passphrase (a single scrypt stanza), as a stream.
///
/// [`AgeWriter::new`] emits the header and payload nonce, [`AgeWriter::push`] takes plaintext
/// in pieces of any size, and [`AgeWriter::finish`] emits the last chunk. Output goes to an
/// `emit` callback that returns `false` when it could not take the bytes; the writer then
/// returns [`AgeError::Sink`] and refuses all further calls, since the file is incomplete.
///
/// The writer holds one chunk (64 KiB plus a 16-byte tag) of plaintext. A full chunk is kept
/// until more data shows that it is not the last one, so a plaintext of an exact multiple of
/// 64 KiB ends with a full last chunk, and only an empty plaintext has an empty last chunk.
/// The buffer and keys are wiped on drop.
pub struct AgeWriter {
    stream: Stream,
    /// Pending plaintext, at most [`CHUNK_SIZE`] bytes. Its capacity is reserved once, so it
    /// never reallocates (which would leave plaintext behind in freed memory).
    buf: Zeroizing<Vec<u8>>,
    /// Set after an emit failure: the output is incomplete, so nothing more may be written.
    failed: bool,
}

impl core::fmt::Debug for AgeWriter {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("AgeWriter")
            .field("pending", &self.buf.len())
            .field("failed", &self.failed)
            .finish_non_exhaustive()
    }
}

/// Appends `src` to `dst` at `*n`.
fn put(dst: &mut [u8; HEAD_CAP], n: &mut usize, src: &[u8]) {
    dst[*n..*n + src.len()].copy_from_slice(src);
    *n += src.len();
}

/// Appends the base64 of `src` to `dst` at `*n`.
fn put_b64(dst: &mut [u8; HEAD_CAP], n: &mut usize, src: &[u8]) {
    *n += base64::encode_into(src, &mut dst[*n..]);
}

impl AgeWriter {
    /// Starts a file encrypted to `pass` with scrypt work factor `log_n` (N = 2^`log_n`, r = 8,
    /// p = 1; [`DEFAULT_WRITE_LOG_N`](crate::DEFAULT_WRITE_LOG_N) is the firmware's choice) and
    /// emits the header and payload nonce. scrypt runs here; it needs 2^`log_n` KiB of RAM.
    ///
    /// # Errors
    ///
    /// - [`AgeError::WorkFactor`]: `log_n` is 0 or above [`MAX_WRITE_LOG_N`].
    /// - [`AgeError::Memory`]: no memory for scrypt or the chunk buffer.
    /// - [`AgeError::Sink`]: `emit` returned `false`.
    pub fn new(
        pass: &[u8],
        log_n: u8,
        rng: &mut dyn CryptoRng,
        emit: &mut dyn FnMut(&[u8]) -> bool,
    ) -> Result<Self, AgeError> {
        if !(1..=MAX_WRITE_LOG_N).contains(&log_n) {
            return Err(AgeError::WorkFactor);
        }
        let mut buf = Zeroizing::new(Vec::new());
        buf.try_reserve_exact(CHUNK_SIZE + TAG_LEN)
            .map_err(|_| AgeError::Memory)?;

        let mut file_key = Zeroizing::new([0u8; FILE_KEY_LEN]);
        rng.fill_bytes(file_key.as_mut());
        let mut salt = [0u8; SALT_LEN];
        rng.fill_bytes(&mut salt);
        let mut payload_nonce = [0u8; PAYLOAD_NONCE_LEN];
        rng.fill_bytes(&mut payload_nonce);

        let wrap_key = scrypt_stanza::wrap_key(pass, &salt, log_n)?;
        let body: [u8; BODY_LEN] = scrypt_stanza::seal_file_key(&wrap_key, &file_key);
        drop(wrap_key);

        let mut head = [0u8; HEAD_CAP];
        let mut n = 0;
        put(&mut head, &mut n, header::VERSION_LINE);
        put(&mut head, &mut n, b"\n-> ");
        put(&mut head, &mut n, scrypt_stanza::TYPE);
        put(&mut head, &mut n, b" ");
        put_b64(&mut head, &mut n, &salt);
        put(&mut head, &mut n, b" ");
        if log_n >= 10 {
            put(&mut head, &mut n, &[b'0' + log_n / 10]);
        }
        put(&mut head, &mut n, &[b'0' + log_n % 10]);
        put(&mut head, &mut n, b"\n");
        // 32 bytes encode to 43 columns: one short body line.
        put_b64(&mut head, &mut n, &body);
        put(&mut head, &mut n, b"\n---");
        let mac: [u8; MAC_LEN] = header::compute_mac(&file_key, &head[..n]);
        put(&mut head, &mut n, b" ");
        put_b64(&mut head, &mut n, &mac);
        put(&mut head, &mut n, b"\n");
        put(&mut head, &mut n, &payload_nonce);

        let stream = Stream::new(&file_key, &payload_nonce);
        if !emit(&head[..n]) {
            return Err(AgeError::Sink);
        }
        Ok(Self {
            stream,
            buf,
            failed: false,
        })
    }

    /// Encrypts the buffered chunk, emits it, and empties the buffer.
    fn flush(&mut self, last: bool, emit: &mut dyn FnMut(&[u8]) -> bool) -> Result<(), AgeError> {
        let tag = self.stream.seal(&mut self.buf, last)?;
        // Within the reserved capacity: the buffer holds at most CHUNK_SIZE bytes here.
        self.buf.extend_from_slice(&tag);
        let ok = emit(&self.buf);
        self.buf.clear();
        if ok {
            Ok(())
        } else {
            self.failed = true;
            Err(AgeError::Sink)
        }
    }

    /// Adds plaintext. Emits each chunk once it is known not to be the last.
    ///
    /// # Errors
    ///
    /// [`AgeError::Sink`]: `emit` returned `false`, now or on an earlier call.
    pub fn push(
        &mut self,
        mut data: &[u8],
        emit: &mut dyn FnMut(&[u8]) -> bool,
    ) -> Result<(), AgeError> {
        if self.failed {
            return Err(AgeError::Sink);
        }
        while !data.is_empty() {
            if self.buf.len() == CHUNK_SIZE {
                // More data follows, so the full chunk is not the last.
                self.flush(false, emit)?;
            }
            let take = (CHUNK_SIZE - self.buf.len()).min(data.len());
            let (head, rest) = data.split_at(take);
            self.buf.extend_from_slice(head);
            data = rest;
        }
        Ok(())
    }

    /// Emits the last chunk (empty only if no plaintext was pushed) and ends the file.
    ///
    /// # Errors
    ///
    /// [`AgeError::Sink`]: `emit` returned `false`, now or on an earlier call.
    pub fn finish(mut self, emit: &mut dyn FnMut(&[u8]) -> bool) -> Result<(), AgeError> {
        if self.failed {
            return Err(AgeError::Sink);
        }
        self.flush(true, emit)
    }
}
