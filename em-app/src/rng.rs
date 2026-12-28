//! RNG adapters: a blocking entropy source, a thread-mode cell and the health-checked handles.
//!
//! Keys come only from [`CryptoHwRng`], which exists only after [`RngCell::confirm`] has run the
//! startup test on the installed source, and which runs the continuous test on every fill.

use core::cell::{Cell, RefCell};

use embassy_sync::blocking_mutex::Mutex;
use meshcore::rng::{CryptoRng, Rng};
use zeroize::Zeroize;

use crate::{Cs, ThreadMode};

/// Bytes drawn by the startup test.
const STARTUP_BYTES: usize = 64;

/// Block size of the continuous test (FIPS 140-2 style: no two consecutive equal blocks).
const BLOCK: usize = 16;

/// Called just before an entropy fault panics (see [`set_fault_hook`]).
type Hook = fn();
static FAULT_HOOK: Mutex<Cs, Cell<Option<Hook>>> = Mutex::new(Cell::new(None));

/// Installs `hook`, which runs once when the entropy source is missing or fails its continuous
/// test, just before the panic. The firmware records the cause in its reset marker there: with
/// `panic=immediate-abort` the panic message is gone, so nothing else can tell this fault from
/// any other. The hook may reset the chip and never return.
pub fn set_fault_hook(hook: fn()) {
    FAULT_HOOK.lock(|h| h.set(Some(hook)));
}

/// An entropy fault: runs the hook, then panics with `msg` (which must start with `entropy`, so
/// the panic is classified as one). For [`EntropySource`]s that detect their own hardware
/// failure (a timeout, a failed on-chip health test).
#[cold]
#[inline(never)]
pub fn entropy_fault(msg: &'static str) -> ! {
    if let Some(hook) = FAULT_HOOK.lock(Cell::get) {
        hook();
    }
    panic!("{msg}")
}

/// A blocking true-random source whose output is ready for key generation: full entropy per
/// bit, after the source's own conditioning (nRF52: the RNG with bias correction on; nRF54L:
/// CRACEN's TRNG with its NIST health tests and conditioning, then SHA-512 over twice the bytes
/// handed out). [`RngCell`] still runs its continuous test on what `fill` returns.
pub trait EntropySource {
    /// Fills `dest` with entropy. A source that detects a hardware failure calls
    /// [`entropy_fault`] (it never returns weak bytes).
    fn fill(&mut self, dest: &mut [u8]);
}

/// Why the entropy source was rejected.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EntropyFault {
    /// No source installed.
    NotInstalled,
    /// The 64-byte startup sample is all equal bytes.
    AllEqual,
    /// The startup sample repeats an 8-byte word.
    RepeatedWords,
}

impl core::fmt::Display for EntropyFault {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(match self {
            Self::NotInstalled => "no entropy source installed",
            Self::AllEqual => "entropy startup test: all bytes equal",
            Self::RepeatedWords => "entropy startup test: repeated 8-byte word",
        })
    }
}

impl core::error::Error for EntropyFault {}

/// The entropy source in a static, shared by thread-mode code only.
pub struct RngCell<E: EntropySource> {
    inner: Mutex<ThreadMode, RefCell<Option<E>>>,
    /// The last block drawn through [`RngCell::fill_tested`] (that path's continuous test).
    tested_last: Mutex<ThreadMode, RefCell<Option<[u8; BLOCK]>>>,
}

impl<E: EntropySource> RngCell<E> {
    /// An empty cell.
    pub const fn new() -> Self {
        Self {
            inner: Mutex::new(RefCell::new(None)),
            tested_last: Mutex::new(RefCell::new(None)),
        }
    }

    /// Installs the source (replacing any earlier one).
    pub fn install(&'static self, e: E) {
        self.inner.lock(|c| *c.borrow_mut() = Some(e));
    }

    /// A jitter-grade handle (`meshcore::rng::Rng`). Not for keys.
    ///
    /// # Panics
    ///
    /// Filling panics (message starting `entropy`) while no source is installed: zeros would be
    /// a silent loss of randomness.
    pub fn rng(&'static self) -> HwRng<E> {
        HwRng(self)
    }

    /// A handle for output that leaves the device (the KISS modem's `GET_RANDOM`): every fill
    /// goes through [`fill_tested`](Self::fill_tested), so a stuck source panics instead of
    /// being handed to the host. Not key-grade (no startup test): use [`confirm`](Self::confirm)
    /// for keys.
    ///
    /// # Panics
    ///
    /// Filling panics (message starting `entropy`) if no source is installed or a block repeats.
    pub fn tested_rng(&'static self) -> TestedRng<E> {
        TestedRng(self)
    }

    /// Runs the startup test (64 bytes; rejects all-equal bytes and repeated 8-byte words) and
    /// returns a key-grade handle whose every fill passes the continuous test (no two
    /// consecutive equal 16-byte fills). [`fill_tested`](Self::fill_tested) compares its first
    /// block with the end of the sample.
    ///
    /// # Errors
    ///
    /// [`EntropyFault`] if no source is installed or the startup test fails.
    pub fn confirm(&'static self) -> Result<CryptoHwRng<E>, EntropyFault> {
        let mut sample = [0u8; STARTUP_BYTES];
        if !self.try_fill(&mut sample) {
            return Err(EntropyFault::NotInstalled);
        }
        let verdict = startup_test(&sample);
        let mut last = [0u8; BLOCK];
        last.copy_from_slice(&sample[STARTUP_BYTES - BLOCK..]);
        sample.zeroize();
        match verdict {
            Ok(()) => {
                // The sample itself is never handed out, so keeping its end gives nothing away.
                self.tested_last.lock(|l| {
                    l.borrow_mut().get_or_insert(last);
                });
                Ok(CryptoHwRng { cell: self, last })
            }
            Err(f) => {
                last.zeroize();
                Err(f)
            }
        }
    }

    /// Fills `dest` in 16-byte blocks under the continuous test (no block equals the one drawn
    /// before it, across calls), for the BLE controller's randomness (pairing keys and nonces).
    ///
    /// # Panics
    ///
    /// If no source is installed, or a block repeats its predecessor: a stuck or missing TRNG is
    /// a hardware fault (the panic message starts with `entropy`).
    pub fn fill_tested(&self, dest: &mut [u8]) {
        for chunk in dest.chunks_mut(BLOCK) {
            let mut block = [0u8; BLOCK];
            if !self.try_fill(&mut block) {
                entropy_fault("entropy source not installed");
            }
            let repeated = self
                .tested_last
                .lock(|l| l.borrow_mut().replace(block) == Some(block));
            if repeated {
                entropy_fault("entropy source failed the continuous test");
            }
            chunk.copy_from_slice(&block[..chunk.len()]);
            block.zeroize();
        }
    }

    /// Fills `dest` from the source; false if none is installed.
    fn try_fill(&self, dest: &mut [u8]) -> bool {
        self.inner.lock(|c| match c.borrow_mut().as_mut() {
            Some(e) => {
                e.fill(dest);
                true
            }
            None => false,
        })
    }
}

impl<E: EntropySource> Default for RngCell<E> {
    fn default() -> Self {
        Self::new()
    }
}

/// The startup test over a full sample: not all bytes equal, and no two 8-byte words equal.
fn startup_test(sample: &[u8; STARTUP_BYTES]) -> Result<(), EntropyFault> {
    if sample.iter().all(|&b| b == sample[0]) {
        return Err(EntropyFault::AllEqual);
    }
    let (words, _) = sample.as_chunks::<8>();
    for (i, a) in words.iter().enumerate() {
        if words[i + 1..].contains(a) {
            return Err(EntropyFault::RepeatedWords);
        }
    }
    Ok(())
}

/// Jitter-grade RNG over the cell.
pub struct HwRng<E: EntropySource + 'static>(&'static RngCell<E>);

impl<E: EntropySource> Rng for HwRng<E> {
    fn fill_bytes(&mut self, dest: &mut [u8]) {
        if !self.0.try_fill(dest) {
            entropy_fault("entropy source not installed");
        }
    }
}

/// RNG whose every fill passes the continuous test of [`RngCell::fill_tested`].
pub struct TestedRng<E: EntropySource + 'static>(&'static RngCell<E>);

impl<E: EntropySource> core::fmt::Debug for TestedRng<E> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("TestedRng").finish_non_exhaustive()
    }
}

impl<E: EntropySource> Rng for TestedRng<E> {
    fn fill_bytes(&mut self, dest: &mut [u8]) {
        self.0.fill_tested(dest);
    }
}

/// Key-grade RNG: obtained only through [`RngCell::confirm`].
pub struct CryptoHwRng<E: EntropySource + 'static> {
    cell: &'static RngCell<E>,
    /// The previous 16-byte block drawn (the continuous test's reference). Output, so it is
    /// wiped on drop.
    last: [u8; BLOCK],
}

impl<E: EntropySource> core::fmt::Debug for CryptoHwRng<E> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("CryptoHwRng").finish_non_exhaustive()
    }
}

impl<E: EntropySource> Rng for CryptoHwRng<E> {
    /// Draws `dest` in 16-byte blocks and compares each with the one before.
    ///
    /// # Panics
    ///
    /// If a block equals its predecessor, or the source has gone: a stuck or missing TRNG is a
    /// hardware fault, and silently continuing would produce guessable keys. The device
    /// resets, and repeated resets reach the fault console.
    fn fill_bytes(&mut self, dest: &mut [u8]) {
        for chunk in dest.chunks_mut(BLOCK) {
            let mut block = [0u8; BLOCK];
            if !self.cell.try_fill(&mut block) {
                entropy_fault("entropy source removed");
            }
            if block == self.last {
                entropy_fault("entropy source failed the continuous test");
            }
            chunk.copy_from_slice(&block[..chunk.len()]);
            self.last = block;
            block.zeroize();
        }
    }
}

impl<E: EntropySource> Drop for CryptoHwRng<E> {
    fn drop(&mut self) {
        self.last.zeroize();
    }
}

impl<E: EntropySource> CryptoRng for CryptoHwRng<E> {}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;
    use std::boxed::Box;
    use std::collections::VecDeque;
    use std::vec::Vec;

    /// Plays back scripted bytes, then a counter pattern.
    struct Script {
        queue: VecDeque<u8>,
        counter: u8,
        fills: usize,
    }

    impl Script {
        fn new(bytes: &[u8]) -> Self {
            Self {
                queue: bytes.iter().copied().collect(),
                counter: 0,
                fills: 0,
            }
        }
    }

    impl EntropySource for Script {
        fn fill(&mut self, dest: &mut [u8]) {
            self.fills += 1;
            for d in dest {
                *d = self.queue.pop_front().unwrap_or_else(|| {
                    self.counter = self.counter.wrapping_mul(73).wrapping_add(41);
                    self.counter
                });
            }
        }
    }

    fn cell(bytes: &[u8]) -> &'static RngCell<Script> {
        let c: &'static RngCell<Script> = Box::leak(Box::new(RngCell::new()));
        c.install(Script::new(bytes));
        c
    }

    fn distinct(n: usize) -> Vec<u8> {
        // Every 8-byte word differs; no two equal bytes in a row.
        (0..n).map(|i| (i * 37 + i / 8 * 11 + 5) as u8).collect()
    }

    #[test]
    fn confirm_without_source() {
        let c: &'static RngCell<Script> = Box::leak(Box::new(RngCell::new()));
        assert_eq!(c.confirm().unwrap_err(), EntropyFault::NotInstalled);
    }

    #[test]
    fn startup_rejects_all_equal() {
        let c = cell(&[0u8; 64]);
        assert_eq!(c.confirm().unwrap_err(), EntropyFault::AllEqual);
        let c = cell(&[0xFFu8; 64]);
        assert_eq!(c.confirm().unwrap_err(), EntropyFault::AllEqual);
    }

    #[test]
    fn startup_rejects_repeated_words() {
        // Period 8.
        let s: Vec<u8> = (0..64u8)
            .map(|i| (i % 8).wrapping_mul(31).wrapping_add(3))
            .collect();
        assert_eq!(cell(&s).confirm().unwrap_err(), EntropyFault::RepeatedWords);
        // Period 16: words 0 and 2 repeat.
        let s: Vec<u8> = (0..64u8)
            .map(|i| (i % 16).wrapping_mul(17).wrapping_add(9))
            .collect();
        assert_eq!(cell(&s).confirm().unwrap_err(), EntropyFault::RepeatedWords);
        // Only the first and last words equal.
        let mut s = distinct(64);
        let first: Vec<u8> = s[..8].to_vec();
        s[56..].copy_from_slice(&first);
        assert_eq!(cell(&s).confirm().unwrap_err(), EntropyFault::RepeatedWords);
    }

    #[test]
    fn startup_accepts_distinct_sample() {
        let c = cell(&distinct(64));
        assert!(c.confirm().is_ok());
    }

    #[test]
    fn confirmed_rng_fills_any_length() {
        let c = cell(&distinct(64));
        let mut r = c.confirm().unwrap();
        for n in [0usize, 1, 15, 16, 17, 32, 33, 100] {
            let mut b = std::vec![0u8; n];
            r.fill_bytes(&mut b);
        }
        // Uses `next_int` through the trait default.
        assert!(r.next_int(5, 6) == 5);
    }

    #[test]
    fn output_is_the_source_stream_in_order() {
        let mut bytes = distinct(64);
        let tail: Vec<u8> = (100..132).collect();
        bytes.extend_from_slice(&tail);
        let c = cell(&bytes);
        let mut r = c.confirm().unwrap();
        let mut out = [0u8; 32];
        r.fill_bytes(&mut out);
        assert_eq!(out.as_slice(), tail.as_slice());
    }

    #[test]
    #[should_panic(expected = "continuous test")]
    fn continuous_test_catches_a_repeated_block() {
        let mut bytes = distinct(64);
        let blk = [9u8; 16];
        bytes.extend_from_slice(&blk);
        bytes.extend_from_slice(&blk);
        let c = cell(&bytes);
        let mut r = c.confirm().unwrap();
        let mut out = [0u8; 16];
        r.fill_bytes(&mut out);
        r.fill_bytes(&mut out);
    }

    #[test]
    #[should_panic(expected = "continuous test")]
    fn continuous_test_covers_the_startup_sample() {
        let bytes = distinct(64);
        let mut again = bytes.clone();
        again.extend_from_slice(&bytes[48..]);
        let c = cell(&again);
        let mut r = c.confirm().unwrap();
        // The first block equals the last block of the startup sample.
        r.fill_bytes(&mut [0u8; 16]);
    }

    #[test]
    fn continuous_test_applies_within_one_fill() {
        let mut bytes = distinct(64);
        bytes.extend_from_slice(&[7u8; 32]);
        let c = cell(&bytes);
        let mut r = c.confirm().unwrap();
        let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            r.fill_bytes(&mut [0u8; 32]);
        }));
        assert!(caught.is_err());
    }

    #[test]
    fn a_fault_runs_the_hook_before_it_panics() {
        use core::sync::atomic::{AtomicUsize, Ordering};
        static HOOKED: AtomicUsize = AtomicUsize::new(0);
        set_fault_hook(|| {
            HOOKED.fetch_add(1, Ordering::SeqCst);
        });
        // A cell with no source installed: the jitter handle faults on its first fill.
        let c: &'static RngCell<Script> = Box::leak(Box::new(RngCell::new()));
        let mut j = c.rng();
        let before = HOOKED.load(Ordering::SeqCst);
        let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            j.fill_bytes(&mut [0u8; 8]);
        }));
        assert!(caught.is_err(), "the fault still panics after the hook");
        assert!(HOOKED.load(Ordering::SeqCst) > before);
    }

    #[test]
    fn jitter_rng_draws_without_the_test() {
        let c = cell(&[5u8; 40]);
        let mut j = c.rng();
        let mut b = [0u8; 8];
        j.fill_bytes(&mut b);
        assert_eq!(b, [5u8; 8]);
        // Equal consecutive draws are fine for jitter.
        j.fill_bytes(&mut b);
        assert_eq!(b, [5u8; 8]);
        let _ = j.next_int(0, 10);
    }

    #[test]
    #[should_panic(expected = "entropy source not installed")]
    fn jitter_rng_without_source_panics() {
        let c: &'static RngCell<Script> = Box::leak(Box::new(RngCell::new()));
        c.rng().fill_bytes(&mut [0xAAu8; 4]);
    }

    #[test]
    #[should_panic(expected = "entropy source not installed")]
    fn tested_fill_without_source_panics() {
        let c: &'static RngCell<Script> = Box::leak(Box::new(RngCell::new()));
        c.fill_tested(&mut [0u8; 4]);
    }

    #[test]
    fn tested_rng_applies_the_continuous_test() {
        let c = cell(&[(0..16u8).collect::<Vec<_>>(), (0..16u8).collect()].concat());
        let mut t = c.tested_rng();
        t.fill_bytes(&mut [0u8; 8]);
        // The second block repeats the first: a fault, not output.
        let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            t.fill_bytes(&mut [0u8; 8]);
        }));
        assert!(caught.is_err());
    }

    #[test]
    fn the_first_tested_block_is_compared_with_the_startup_sample() {
        let mut sample = distinct(64);
        sample.extend_from_within(48..);
        let c = cell(&sample);
        c.confirm().unwrap();
        let mut t = c.tested_rng();
        let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            t.fill_bytes(&mut [0u8; 16]);
        }));
        assert!(caught.is_err());
    }

    #[test]
    fn tested_fill_passes_distinct_blocks_in_order() {
        let c = cell(&(0..40u8).collect::<Vec<_>>());
        let mut out = [0u8; 20];
        c.fill_tested(&mut out);
        assert_eq!(out.as_slice(), (0..20u8).collect::<Vec<_>>().as_slice());
        // The 4 spare bytes of the second block are discarded, as in the confirmed handle.
        c.fill_tested(&mut [0u8; 1]);
    }

    #[test]
    #[should_panic(expected = "continuous test")]
    fn tested_fill_catches_a_repeated_block_across_calls() {
        let c = cell(&[7u8; 32]);
        c.fill_tested(&mut [0u8; 16]);
        c.fill_tested(&mut [0u8; 16]);
    }

    #[test]
    fn fault_display_is_informative() {
        use std::string::ToString;
        assert!(EntropyFault::AllEqual.to_string().contains("equal"));
        assert!(EntropyFault::NotInstalled.to_string().contains("installed"));
        assert!(EntropyFault::RepeatedWords.to_string().contains("repeated"));
    }
}
