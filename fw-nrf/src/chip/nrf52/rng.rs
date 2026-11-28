//! The hardware TRNG as an entropy source, and the SDC's RNG over the shared cell
//! (P4-DESIGN section 7).
//!
//! The SoftDevice Controller calls its RNG only from `mpsl_low_priority_process` (thread mode:
//! `mpsl_task` or the flash bridge), so sharing the one TRNG through the thread-mode mutex of
//! [`RngCell`] is sound; an interrupt-context call would panic.

use em_app::{EntropySource, RngCell};
use embassy_nrf::Peri;
use embassy_nrf::mode::Blocking;
use embassy_nrf::peripherals::RNG;
use embassy_nrf::rng::Rng;
use rand_core::{CryptoRng, RngCore};

/// The nRF52840 RNG peripheral, bias correction on.
pub struct NrfEntropy {
    rng: Rng<'static, Blocking>,
}

impl core::fmt::Debug for NrfEntropy {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("NrfEntropy").finish_non_exhaustive()
    }
}

impl NrfEntropy {
    /// Takes the RNG peripheral and turns bias correction on.
    pub fn new(rng: Peri<'static, RNG>) -> Self {
        let rng = Rng::new_blocking(rng);
        rng.set_bias_correction(true);
        Self { rng }
    }
}

impl EntropySource for NrfEntropy {
    fn fill(&mut self, dest: &mut [u8]) {
        self.rng.blocking_fill_bytes(dest);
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
        // Same continuous health test as the identity RNG; panics (label "rng fault") if the
        // source is missing or stuck.
        self.0.fill_tested(dest);
    }
}

impl CryptoRng for SdcRng {}
