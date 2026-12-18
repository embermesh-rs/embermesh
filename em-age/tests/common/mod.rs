//! Helpers shared by the integration tests.

#![allow(dead_code)] // Each test binary uses a different subset.

use core::convert::Infallible;

use em_age::{AgeError, AgeWriter};

/// A deterministic RNG (SplitMix64) for tests only. It is not cryptographically secure; it is
/// marked `TryCryptoRng` because the writer requires that bound.
pub struct TestRng(pub u64);

impl rand_core::TryRng for TestRng {
    type Error = Infallible;

    fn try_next_u32(&mut self) -> Result<u32, Infallible> {
        Ok((self.try_next_u64()? >> 32) as u32)
    }

    fn try_next_u64(&mut self) -> Result<u64, Infallible> {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        Ok(z ^ (z >> 31))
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

/// The work factor the tests write with unless they test it: low, so debug builds stay fast.
pub const TEST_LOG_N: u8 = 2;

/// Deterministic plaintext of `len` bytes.
pub fn plaintext(len: usize, seed: u64) -> Vec<u8> {
    let mut v = vec![0u8; len];
    rand_core::Rng::fill_bytes(&mut TestRng(seed), &mut v);
    v
}

/// Encrypts `plain`, pushing it in pieces of `piece` bytes, and returns the file and the sizes
/// of each emitted write.
pub fn encrypt_pieces(
    plain: &[u8],
    pass: &[u8],
    log_n: u8,
    piece: usize,
    seed: u64,
) -> Result<(Vec<u8>, Vec<usize>), AgeError> {
    let mut out = Vec::new();
    let mut writes = Vec::new();
    let mut emit = |b: &[u8]| {
        out.extend_from_slice(b);
        writes.push(b.len());
        true
    };
    let mut w = AgeWriter::new(pass, log_n, &mut TestRng(seed), &mut emit)?;
    for p in plain.chunks(piece.max(1)) {
        w.push(p, &mut emit)?;
    }
    w.finish(&mut emit)?;
    Ok((out, writes))
}

/// Encrypts `plain` in one push.
pub fn encrypt(plain: &[u8], pass: &[u8], log_n: u8) -> Vec<u8> {
    encrypt_pieces(plain, pass, log_n, plain.len(), 1)
        .expect("encrypt")
        .0
}

/// The byte offset where the payload chunks start (after header and payload nonce).
pub fn payload_start(file: &[u8]) -> usize {
    let mac_line = file
        .windows(4)
        .position(|w| w == b"\n---")
        .expect("MAC line")
        + 1;
    let end = mac_line
        + file[mac_line..]
            .iter()
            .position(|&b| b == b'\n')
            .expect("LF")
        + 1;
    end + 16
}
