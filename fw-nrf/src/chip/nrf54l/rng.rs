//! CRACEN's TRNG as the entropy source, and the SDC's RNG over the shared cell (P7-DESIGN C2, C9).
//!
//! CRACEN runs with its ring oscillators, its NIST start-up and online health tests and its
//! conditioning function (the reset values of `RNGCONTROL.CONTROL`, written explicitly by the
//! vendored driver, patch 3). On top of that every 64 bytes handed out are the SHA-512 of 128
//! fresh CRACEN bytes, so a weaker-than-specified source still yields full-entropy output for
//! key generation. There is no counter or state in the hash input: a stuck source gives
//! repeating output, which the cell's continuous test catches. A CRACEN timeout or Error state
//! is an entropy fault (`em_app::entropy_fault`: the D154 Rng marker, then the reset).
//!
//! The SoftDevice Controller calls its RNG only from `mpsl_low_priority_process` (thread mode:
//! `mpsl_task` or the flash bridge), so sharing the one source through the thread-mode mutex of
//! [`RngCell`] is sound; an interrupt-context call would panic.

use em_app::{EntropySource, RngCell, entropy_fault};
use embassy_nrf::Peri;
use embassy_nrf::cracen::Cracen;
use embassy_nrf::mode::Blocking;
use embassy_nrf::peripherals::CRACEN;
use rand_core::{CryptoRng, RngCore};
use sha2::{Digest, Sha512};
use zeroize::Zeroize;

/// Bytes of conditioned output per hash.
const OUT: usize = 64;
/// CRACEN bytes hashed per output block (twice the output).
const RAW: usize = 2 * OUT;

/// CRACEN's random number generator, used blocking, conditioned with SHA-512.
pub struct NrfEntropy {
    rng: Cracen<'static, Blocking>,
    /// Conditioned bytes not handed out yet: `pool[used..]`.
    pool: [u8; OUT],
    used: usize,
}

impl core::fmt::Debug for NrfEntropy {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("NrfEntropy").finish_non_exhaustive()
    }
}

impl NrfEntropy {
    /// Takes CRACEN (the driver starts and stops its TRNG around every fill).
    pub fn new(p: Peri<'static, CRACEN>) -> Self {
        Self {
            rng: Cracen::new_blocking(p),
            pool: [0; OUT],
            used: OUT,
        }
    }

    /// Refills the pool: SHA-512 of [`RAW`] fresh CRACEN bytes.
    fn refill(&mut self) {
        let mut raw = [0u8; RAW];
        if self.rng.try_blocking_fill_bytes(&mut raw).is_err() {
            raw.zeroize();
            entropy_fault("entropy source CRACEN failed (timeout or health test)");
        }
        Sha512::new_with_prefix(raw).finalize_into((&mut self.pool).into());
        raw.zeroize();
        self.used = 0;
    }
}

impl EntropySource for NrfEntropy {
    fn fill(&mut self, dest: &mut [u8]) {
        let mut off = 0;
        while off < dest.len() {
            if self.used == OUT {
                self.refill();
            }
            let n = (dest.len() - off).min(OUT - self.used);
            dest[off..off + n].copy_from_slice(&self.pool[self.used..self.used + n]);
            // Handed-out bytes do not stay in RAM.
            self.pool[self.used..self.used + n].zeroize();
            self.used += n;
            off += n;
        }
    }
}

/// The RNG handed to `nrf-sdc` (called from thread mode only, through the cell).
pub struct SdcRng(pub &'static RngCell<NrfEntropy>);

impl core::fmt::Debug for SdcRng {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("SdcRng").finish_non_exhaustive()
    }
}

impl RngCore for SdcRng {
    fn next_u32(&mut self) -> u32 {
        let mut b = [0u8; 4];
        self.fill_bytes(&mut b);
        u32::from_le_bytes(b)
    }

    fn next_u64(&mut self) -> u64 {
        let mut b = [0u8; 8];
        self.fill_bytes(&mut b);
        u64::from_le_bytes(b)
    }

    fn fill_bytes(&mut self, dest: &mut [u8]) {
        // Same continuous health test as the identity RNG; aborts (label "rng fault") if the
        // source is missing or stuck.
        self.0.fill_tested(dest);
    }
}

impl CryptoRng for SdcRng {}
