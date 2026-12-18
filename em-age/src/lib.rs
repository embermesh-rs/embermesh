//! age v1 files ([C2SP age](https://github.com/C2SP/C2SP/blob/main/age.md)) encrypted to a
//! passphrase: the firmware writes backups with [`AgeWriter`], and the web flasher and tests
//! read them with [`decrypt`]. The files open with `age -d` and `rage -d`.
//!
//! Only the scrypt recipient is implemented, and it must be the header's only stanza. No ASCII
//! armor. `no_std` plus `alloc`, no `unsafe`. The decoder parses untrusted input: every error is
//! an [`AgeError`], never a panic, and no plaintext is released before all of it authenticates.
//!
//! Format, briefly: a text header (`age-encryption.org/v1`, the stanza
//! `-> scrypt <salt> <logN>` with the file key wrapped under the scrypt key, and an HMAC-SHA-256
//! over the header), a 16-byte payload nonce, then the plaintext in 64 KiB chunks of
//! ChaCha20-Poly1305 under a key derived from the file key and that nonce. Each chunk nonce is
//! an 11-byte big-endian counter and a byte that is 1 only on the last chunk.

#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;
#[cfg(test)]
extern crate std;

mod base64;
mod decrypt;
mod header;
mod scrypt_stanza;
mod stream;
mod writer;

#[cfg(test)]
mod testkit;

pub use decrypt::decrypt;
pub use stream::CHUNK_SIZE;
pub use writer::{AgeWriter, MAX_WRITE_LOG_N};

/// The scrypt work factor the firmware writes with: N = 2^10, 1 MiB of RAM. A low factor is
/// enough because the passphrase is generated with high entropy, not chosen by a person.
pub const DEFAULT_WRITE_LOG_N: u8 = 10;

/// The highest work factor [`decrypt`] should accept by default: N = 2^18, 256 MiB of RAM.
pub const DEFAULT_MAX_LOG_N: u8 = 18;

/// Why writing or reading an age file failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AgeError {
    /// Not a valid age v1 file, or not one encrypted to a single passphrase.
    Format,
    /// The scrypt work factor is out of range: above the reader's limit, or not one the writer
    /// accepts.
    WorkFactor,
    /// The passphrase does not open the file.
    BadPassphrase,
    /// The file is damaged or incomplete: the header MAC or a payload chunk does not
    /// authenticate, or the payload is truncated.
    Corrupt,
    /// The output callback did not take the bytes.
    Sink,
    /// Not enough memory for scrypt or the buffers.
    Memory,
}

impl core::fmt::Display for AgeError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(match self {
            Self::Format => "not an age file encrypted to a passphrase",
            Self::WorkFactor => "scrypt work factor out of range",
            Self::BadPassphrase => "wrong passphrase",
            Self::Corrupt => "age file damaged or incomplete",
            Self::Sink => "could not write the output",
            Self::Memory => "out of memory",
        })
    }
}

impl core::error::Error for AgeError {}
