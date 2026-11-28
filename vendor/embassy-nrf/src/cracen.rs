//! CRACEN - Cryptographic Accelerator Engine driver.

#![macro_use]

use core::marker::PhantomData;

use crate::mode::{Blocking, Mode};
use crate::{Peri, interrupt, pac, peripherals};

/// An RNG failure (EmberMesh patch 3, PATCHES.md).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum Error {
    /// The RNG did not start, or produced no word, within the poll limit.
    Timeout,
    /// The RNG state machine is in its Error state (a failed NIST start-up or online test).
    HealthTest,
}

/// Status polls before a wait gives up: at 128 MHz and at least a dozen cycles per peripheral
/// read, about 1 s at most, far below a watchdog period. A healthy RNG starts and delivers a
/// word in well under a millisecond, so the limit is only reached when the hardware is broken.
const POLL_LIMIT: u32 = 8_000_000;

/// A wrapper around an nRF54 CRACEN peripheral.
///
/// It has a blocking api through `rand`.
pub struct Cracen<'d, M: Mode> {
    _peri: Peri<'d, peripherals::CRACEN>,
    /// `ENABLE.RNG` was off and this driver turned it on (it then turns it off again).
    enabled_rng: bool,
    _p: PhantomData<M>,
}

impl<'d> Cracen<'d, Blocking> {
    /// Create a new CRACEN driver.
    pub fn new_blocking(_peri: Peri<'d, peripherals::CRACEN>) -> Self {
        Self {
            _peri,
            enabled_rng: false,
            _p: PhantomData,
        }
    }
}

impl<'d, M: Mode> Cracen<'d, M> {
    fn regs() -> pac::cracen::Cracen {
        pac::CRACEN
    }

    fn core() -> pac::cracencore::Cracencore {
        pac::CRACENCORE
    }

    fn state() -> pac::cracencore::vals::State {
        Self::core().rngcontrol().status().read().state()
    }

    fn start_rng(&mut self) -> Result<(), Error> {
        use pac::cracencore::vals::{Condbypass, State, Testen};

        // Read-modify-write: only the RNG bit, and only if it was off.
        let r = Self::regs();
        self.enabled_rng = !r.enable().read().rng();
        if self.enabled_rng {
            r.enable().modify(|w| w.set_rng(true));
        }

        let r = Self::core();

        #[cfg(feature = "_nrf54lm20")]
        r.rngcontrol().cooldownperiod().write(|w| {
            w.set_cooldownperiod(0);
        });

        // The ring oscillators as the noise source, the conditioning function and the health
        // tests in use (the register's reset values, written explicitly).
        r.rngcontrol().control().write(|w| {
            w.set_enable(true);
            w.set_lfsren(false);
            w.set_testen(Testen::Normal);
            w.set_condbypass(Condbypass::Normal);
            w.set_healthtestbypass(false);
        });

        for _ in 0..POLL_LIMIT {
            match Self::state() {
                State::Reset | State::Startup => {}
                State::Idleron | State::Idleroff | State::Fillfifo => return Ok(()),
                _ => return Err(Error::HealthTest),
            }
        }
        Err(Error::Timeout)
    }

    fn stop_rng(&mut self) {
        #[cfg(not(feature = "_nrf54lm20"))]
        {
            let r = Self::core();
            r.rngcontrol().control().write(|w| {
                w.set_enable(false);
            });

            // Bounded: a broken RNG must not hang the caller here either.
            for _ in 0..POLL_LIMIT {
                if Self::state() == pac::cracencore::vals::State::Reset {
                    break;
                }
            }
        }

        if self.enabled_rng {
            Self::regs().enable().modify(|w| w.set_rng(false));
            self.enabled_rng = false;
        }
    }

    /// Waits for a word in the FIFO.
    fn wait_word() -> Result<(), Error> {
        let r = Self::core();
        for _ in 0..POLL_LIMIT {
            if Self::state() == pac::cracencore::vals::State::Error {
                return Err(Error::HealthTest);
            }
            if r.rngcontrol().fifolevel().read() != 0 {
                return Ok(());
            }
        }
        Err(Error::Timeout)
    }

    fn fill_started(dest: &mut [u8]) -> Result<(), Error> {
        let r = Self::core();
        for chunk in dest.chunks_mut(4) {
            Self::wait_word()?;
            let word = r.rngcontrol().fifo(0).read().to_ne_bytes();
            let to_copy = word.len().min(chunk.len());
            chunk[..to_copy].copy_from_slice(&word[..to_copy]);
        }
        Ok(())
    }

    /// Fill the buffer with random bytes, blocking, or report why the RNG failed (a start or a
    /// word that never comes, or a failed health test). On an error `dest` holds no usable
    /// randomness.
    pub fn try_blocking_fill_bytes(&mut self, dest: &mut [u8]) -> Result<(), Error> {
        if dest.is_empty() {
            return Ok(());
        }
        let res = self.start_rng().and_then(|()| Self::fill_started(dest));
        self.stop_rng();
        res
    }

    /// Fill the buffer with random bytes, blocking version.
    ///
    /// # Panics
    ///
    /// If the RNG fails ([`Self::try_blocking_fill_bytes`]); it used to spin forever.
    pub fn blocking_fill_bytes(&mut self, dest: &mut [u8]) {
        if self.try_blocking_fill_bytes(dest).is_err() {
            panic!("CRACEN RNG failed");
        }
    }

    /// Generate a random u32
    pub fn blocking_next_u32(&mut self) -> u32 {
        let mut bytes = [0; 4];
        self.blocking_fill_bytes(&mut bytes);
        // We don't care about the endianness, so just use the native one.
        u32::from_ne_bytes(bytes)
    }

    /// Generate a random u64
    pub fn blocking_next_u64(&mut self) -> u64 {
        let mut bytes = [0; 8];
        self.blocking_fill_bytes(&mut bytes);
        u64::from_ne_bytes(bytes)
    }
}

impl<'d, M: Mode> Drop for Cracen<'d, M> {
    fn drop(&mut self) {
        // nothing to do here, since we stop+disable rng for each operation.
    }
}

impl<'d, M: Mode> rand_core_06::RngCore for Cracen<'d, M> {
    fn fill_bytes(&mut self, dest: &mut [u8]) {
        self.blocking_fill_bytes(dest);
    }
    fn next_u32(&mut self) -> u32 {
        self.blocking_next_u32()
    }
    fn next_u64(&mut self) -> u64 {
        self.blocking_next_u64()
    }
    fn try_fill_bytes(&mut self, dest: &mut [u8]) -> Result<(), rand_core_06::Error> {
        self.blocking_fill_bytes(dest);
        Ok(())
    }
}

impl<'d, M: Mode> rand_core_06::CryptoRng for Cracen<'d, M> {}

impl<'d, M: Mode> rand_core_09::RngCore for Cracen<'d, M> {
    fn fill_bytes(&mut self, dest: &mut [u8]) {
        self.blocking_fill_bytes(dest);
    }
    fn next_u32(&mut self) -> u32 {
        self.blocking_next_u32()
    }
    fn next_u64(&mut self) -> u64 {
        self.blocking_next_u64()
    }
}

impl<'d, M: Mode> rand_core_09::CryptoRng for Cracen<'d, M> {}

impl<'d, M: Mode> rand_core_10::TryRng for Cracen<'d, M> {
    type Error = core::convert::Infallible;

    fn try_next_u32(&mut self) -> Result<u32, Self::Error> {
        Ok(self.blocking_next_u32())
    }

    fn try_next_u64(&mut self) -> Result<u64, Self::Error> {
        Ok(self.blocking_next_u64())
    }

    fn try_fill_bytes(&mut self, dest: &mut [u8]) -> Result<(), Self::Error> {
        self.blocking_fill_bytes(dest);
        Ok(())
    }
}

impl<'d, M: Mode> rand_core_10::TryCryptoRng for Cracen<'d, M> {}

pub(crate) trait SealedInstance {}

/// CRACEN peripheral instance.
#[allow(private_bounds)]
pub trait Instance: SealedInstance + 'static + Send {
    /// Interrupt for this peripheral.
    type Interrupt: interrupt::typelevel::Interrupt;
}

macro_rules! impl_cracen {
    ($type:ident, $pac_type:ident, $irq:ident) => {
        impl crate::cracen::SealedInstance for peripherals::$type {}
        impl crate::cracen::Instance for peripherals::$type {
            type Interrupt = crate::interrupt::typelevel::$irq;
        }
    };
}
