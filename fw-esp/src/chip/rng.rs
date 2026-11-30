//! The entropy source: the ESP32-S3 RNG as a true RNG, conditioned with SHA-512.
//!
//! The RNG register only yields true random numbers while an entropy source runs: the RF
//! subsystem, or the SAR ADC noise that esp-hal's `TrngSource` sets up. `TrngSource` holds ADC1
//! for the whole run (it lives inside [`EspEntropy`], which the firmware keeps in a static and
//! never drops), so the source is on before the first draw and never turns off.
//!
//! Without an entropy source the register still returns well-distributed numbers: it falls back to
//! a PRNG. No statistical test on the output can tell that apart, so the startup and continuous
//! tests of `em_app::RngCell`, and the repetition count test here, only detect a stuck source,
//! not PRNG mode. PRNG mode is caught by reading the entropy setup back from the hardware
//! ([`setup_ok`]) before and after every block: the RC_FAST clock to the RNG
//! (`APB_CTRL.WIFI_CLK_EN` bit 15, `RTC_CNTL.CLK_CONF.DIG_CLK8M_EN`), the SAR ADC forced on
//! (`SENS.SAR_POWER_XPD_SAR.FORCE_XPD_SAR == 3`) and sampling (`APB_SARADC.CTRL2.TIMER_EN`), and
//! the SAR test-input switches on the analog I2C bus (register 7: `ADC_SAR1_ENCAL_REF`,
//! `ADC_SAR_ENT_RTC`, `ADC_SAR_ENT_TSENS` set, `ADC_SAR_DTEST_RTC == 1`). A block is drawn and
//! both checks run in one critical section, so the temperature reading (which lifts
//! `ADC_SAR_ENT_TSENS` inside its own critical section and puts it back) cannot interleave, and
//! neither can the radio stack's threads. Any mismatch is an entropy fault
//! (`em_app::entropy_fault`: the Rng panic-source marker, then the reset), as a failed CRACEN
//! fill is on the nRF54L; the bytes already written to the destination are wiped first.
//!
//! Conditioning ([`condition`]): every output block of up to 64 bytes is the SHA-512 of 128 fresh
//! raw bytes, so at least twice as many raw bytes go in as come out. A short fill costs a whole
//! block: the key-grade and tested fills of `em_app::RngCell` draw 16 bytes at a time, so they hash
//! 128 raw bytes per 16 output bytes (8:1). The rest of a digest is wiped, never kept for a later
//! fill, so no conditioned output stays in RAM between fills. There is no counter or state in the
//! hash input: a stuck source gives repeating output, which the continuous test catches. The raw
//! 32-bit words also go through a repetition count test before hashing ([`RepetitionCount`]).
//!
//! What is not wiped: the SHA-512 core state that `sha2` leaves in its stack frame after the last
//! compression. It is a function of the raw block, not the raw bytes themselves, and the stack is
//! reused by the next calls.
//!
//! The hardware-free parts are at the top of this file, so the host tests compile them; the TRNG
//! and the register reads are in `hw`.

use sha2::{Digest, Sha512};
use zeroize::Zeroize;

/// Output bytes per SHA-512 block.
pub(crate) const OUT: usize = 64;
/// Raw bytes hashed per output block (twice the output).
pub(crate) const RAW: usize = 2 * OUT;

/// The raw source stopped, or its setup or its output failed a check.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SourceLost;

/// Fills `dest` block by block: each block of up to [`OUT`] bytes is the start of the SHA-512 of
/// [`RAW`] bytes that `draw` writes into a fresh buffer. `draw` returns false if the source failed;
/// then `dest` is wiped (no partial output) and [`SourceLost`] returned. The raw buffer and each
/// digest are wiped after use.
pub(crate) fn condition(
    dest: &mut [u8],
    mut draw: impl FnMut(&mut [u8; RAW]) -> bool,
) -> Result<(), SourceLost> {
    let mut raw = [0u8; RAW];
    for chunk in dest.chunks_mut(OUT) {
        if !draw(&mut raw) {
            raw.zeroize();
            dest.zeroize();
            return Err(SourceLost);
        }
        let mut digest = Sha512::digest(raw.as_slice());
        raw.zeroize();
        chunk.copy_from_slice(&digest[..chunk.len()]);
        digest.as_mut_slice().zeroize();
    }
    Ok(())
}

/// The bits of analog I2C register 7 of the SAR ADC block that the entropy setup owns:
/// `ADC_SAR1_ENCAL_REF` (4), `ADC_SAR_ENT_RTC` (3), `ADC_SAR_ENT_TSENS` (2), `ADC_SAR_DTEST_RTC`
/// (1..0).
pub(crate) const SAR_TEST_MASK: u8 = 0b1_1111;
/// Their values while the entropy source runs (esp-hal's `ensure_randomness`).
pub(crate) const SAR_TEST_ON: u8 = 0b1_1101;

/// The entropy setup as read back from the hardware.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Setup {
    /// `APB_CTRL.WIFI_CLK_EN`, the whole register.
    pub wifi_clk_en: u32,
    /// `RTC_CNTL.CLK_CONF.DIG_CLK8M_EN`.
    pub dig_clk8m_en: bool,
    /// `SENS.SAR_POWER_XPD_SAR.FORCE_XPD_SAR`.
    pub force_xpd_sar: u8,
    /// `APB_SARADC.CTRL2.TIMER_EN`.
    pub saradc_timer_en: bool,
    /// Analog I2C register 7 of the SAR ADC block.
    pub sar_test: u8,
}

/// Whether `s` is the setup that makes the RNG a true RNG.
pub(crate) const fn setup_ok(s: &Setup) -> bool {
    s.wifi_clk_en & (1 << 15) != 0
        && s.dig_clk8m_en
        && s.force_xpd_sar == 3
        && s.saradc_timer_en
        && s.sar_test & SAR_TEST_MASK == SAR_TEST_ON
}

/// Words in a row with the same value that the repetition count test rejects: SP 800-90B 4.4.1,
/// `C = 1 + ceil(20 / H)` for a false alarm rate of 2^-20 with a conservative assumed min-entropy
/// of H = 8 bits per 32-bit word.
pub(crate) const RCT_CUTOFF: u32 = 4;

/// The repetition count test on the raw 32-bit words, across blocks and fills.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct RepetitionCount {
    last: Option<u32>,
    run: u32,
}

impl RepetitionCount {
    /// A test that has seen no word.
    pub(crate) const fn new() -> Self {
        Self { last: None, run: 0 }
    }

    /// Feeds one word; false once [`RCT_CUTOFF`] equal words came in a row.
    pub(crate) fn feed(&mut self, word: u32) -> bool {
        if self.last == Some(word) {
            self.run += 1;
        } else {
            self.last = Some(word);
            self.run = 1;
        }
        self.run < RCT_CUTOFF
    }

    /// Feeds the little-endian words of `raw` in order; false at the first word that fails.
    pub(crate) fn feed_block(&mut self, raw: &[u8; RAW]) -> bool {
        let (words, _) = raw.as_chunks::<4>();
        words.iter().all(|w| self.feed(u32::from_le_bytes(*w)))
    }
}

#[cfg(target_os = "none")]
pub use hw::EspEntropy;

#[cfg(target_os = "none")]
mod hw {
    use em_app::{EntropySource, entropy_fault};
    use embassy_sync::blocking_mutex::CriticalSectionMutex;
    use esp_hal::peripherals::{ADC1, APB_CTRL, APB_SARADC, LPWR, RNG, SENS};
    use esp_hal::rng::{Trng, TrngSource};

    use super::{RepetitionCount, Setup, condition, setup_ok};

    /// The SAR ADC's analog I2C block, its host id, and the test-input register.
    const I2C_SAR_ADC: u8 = 0x69;
    const I2C_SAR_ADC_HOSTID: u8 = 1;
    const SAR_TEST_REG: u8 = 7;

    #[allow(unsafe_code)] // The ROM's analog I2C read (esp-hal declares the same routine).
    unsafe extern "C" {
        /// ROM: reads register `reg_add` of analog I2C block `block`.
        fn esp_rom_regi2c_read(block: u8, block_hostid: u8, reg_add: u8) -> u8;
    }

    /// Reads the entropy setup back from the hardware. Call inside a critical section.
    #[allow(unsafe_code)] // ROM call, see the SAFETY comment.
    fn read_setup() -> Setup {
        // SAFETY: the ESP32-S3 ROM routine esp-hal itself uses, with the SAR ADC block, its host
        // id and a register of that block. It only reads; the caller's critical section keeps
        // other users of the bus (the temperature reading, the radio stack) from interleaving.
        let sar_test =
            unsafe { esp_rom_regi2c_read(I2C_SAR_ADC, I2C_SAR_ADC_HOSTID, SAR_TEST_REG) };
        Setup {
            wifi_clk_en: APB_CTRL::regs().wifi_clk_en().read().bits(),
            dig_clk8m_en: LPWR::regs().clk_conf().read().dig_clk8m_en().bit_is_set(),
            force_xpd_sar: SENS::regs()
                .sar_power_xpd_sar()
                .read()
                .force_xpd_sar()
                .bits(),
            saradc_timer_en: APB_SARADC::regs().ctrl2().read().timer_en().bit_is_set(),
            sar_test,
        }
    }

    /// The TRNG and the source that keeps it a true RNG (holds ADC1 for the whole run).
    pub struct EspEntropy {
        /// Keeps the entropy source on; dropping it would turn the RNG into a PRNG.
        _source: TrngSource<'static>,
        /// `None` if the TRNG did not come up: every fill then faults.
        trng: Option<Trng>,
        /// The repetition count test over every raw word drawn.
        rct: RepetitionCount,
    }

    impl core::fmt::Debug for EspEntropy {
        fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
            f.debug_struct("EspEntropy")
                .field("trng", &self.trng.is_some())
                .finish_non_exhaustive()
        }
    }

    impl EspEntropy {
        /// Turns the entropy source on (ADC1 is held from here on) and opens the TRNG.
        pub fn new(rng: RNG<'static>, adc1: ADC1<'static>) -> Self {
            let source = TrngSource::new(rng, adc1);
            Self {
                _source: source,
                trng: Trng::try_new().ok(),
                rct: RepetitionCount::new(),
            }
        }
    }

    impl EntropySource for EspEntropy {
        /// Draws at least 2*n raw bytes from the TRNG and outputs SHA-512 of them (64 bytes per
        /// block). Calls `em_app::entropy_fault("entropy source lost")` if the TRNG did not come
        /// up, its hardware setup is not the entropy setup before or after a block, or the raw
        /// words fail the repetition count test.
        fn fill(&mut self, dest: &mut [u8]) {
            let Some(trng) = self.trng.as_ref() else {
                dest.fill(0);
                entropy_fault("entropy source lost");
            };
            let rct = &mut self.rct;
            let drawn = condition(dest, |raw| {
                CriticalSectionMutex::new(()).lock(|_| {
                    if !TrngSource::is_enabled() || !setup_ok(&read_setup()) {
                        return false;
                    }
                    trng.read(raw);
                    setup_ok(&read_setup()) && rct.feed_block(raw)
                })
            });
            if drawn.is_err() {
                entropy_fault("entropy source lost");
            }
        }
    }
}

#[cfg(all(test, not(target_os = "none")))]
mod tests {
    use super::*;

    /// A raw source that hands out a running byte counter, and counts the bytes it gave.
    struct Counter {
        next: u8,
        drawn: usize,
    }

    impl Counter {
        fn new() -> Self {
            Self { next: 0, drawn: 0 }
        }

        fn draw(&mut self, raw: &mut [u8; RAW]) -> bool {
            for b in raw.iter_mut() {
                *b = self.next;
                self.next = self.next.wrapping_add(1);
            }
            self.drawn += RAW;
            true
        }
    }

    fn sha512(data: &[u8]) -> [u8; 64] {
        Sha512::digest(data).into()
    }

    fn hex(s: &str) -> std::vec::Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).expect("hex"))
            .collect()
    }

    #[test]
    fn known_answer_over_128_raw_bytes() {
        // SHA-512 of the bytes 0x00..=0x7F (computed independently with Python's hashlib).
        let want = hex(
            "1dffd5e3adb71d45d2245939665521ae001a317a03720a45732ba1900ca3b8351fc5c9b4ca513eba6f80bc7b1d1fdad4abd13491cb824d61b08d8c0e1561b3f7",
        );
        let mut c = Counter::new();
        let mut out = [0u8; OUT];
        condition(&mut out, |r| c.draw(r)).expect("source runs");
        assert_eq!(out.as_slice(), want.as_slice());
        assert_eq!(c.drawn, RAW);
    }

    #[test]
    fn each_block_hashes_its_own_fresh_raw_bytes() {
        let mut c = Counter::new();
        let mut out = [0u8; 2 * OUT + 2];
        condition(&mut out, |r| c.draw(r)).expect("source runs");
        let raw: std::vec::Vec<u8> = (0..3 * RAW).map(|i| i as u8).collect();
        assert_eq!(&out[..OUT], &sha512(&raw[..RAW])[..]);
        assert_eq!(&out[OUT..2 * OUT], &sha512(&raw[RAW..2 * RAW])[..]);
        assert_eq!(&out[2 * OUT..], &sha512(&raw[2 * RAW..])[..2]);
        assert_ne!(&out[..OUT], &out[OUT..2 * OUT]);
    }

    #[test]
    fn at_least_twice_the_output_is_drawn() {
        for n in [1usize, 15, 16, 63, 64, 65, 127, 128, 129, 1000] {
            let mut c = Counter::new();
            let mut out = std::vec![0u8; n];
            condition(&mut out, |r| c.draw(r)).expect("source runs");
            assert_eq!(c.drawn, n.div_ceil(OUT) * RAW, "n = {n}");
            assert!(c.drawn >= 2 * n, "n = {n}");
        }
    }

    #[test]
    fn short_fill_is_the_digest_prefix() {
        let mut c = Counter::new();
        let mut out = [0u8; 16];
        condition(&mut out, |r| c.draw(r)).expect("source runs");
        let raw: std::vec::Vec<u8> = (0..RAW).map(|i| i as u8).collect();
        assert_eq!(&out[..], &sha512(&raw)[..16]);
    }

    #[test]
    fn empty_fill_draws_nothing() {
        let mut calls = 0;
        let mut out = [0u8; 0];
        condition(&mut out, |_| {
            calls += 1;
            true
        })
        .expect("nothing to draw");
        assert_eq!(calls, 0);
    }

    #[test]
    fn lost_source_on_the_first_block_writes_nothing() {
        let mut out = [0xAAu8; 40];
        assert_eq!(condition(&mut out, |_| false), Err(SourceLost));
        assert!(out.iter().all(|&b| b == 0));
    }

    #[test]
    fn lost_source_midway_wipes_the_blocks_already_written() {
        let mut c = Counter::new();
        let mut calls = 0;
        let mut out = [0xAAu8; 3 * OUT];
        let r = condition(&mut out, |raw| {
            calls += 1;
            calls < 3 && c.draw(raw)
        });
        assert_eq!(r, Err(SourceLost));
        assert_eq!(calls, 3);
        assert!(out.iter().all(|&b| b == 0));
    }

    #[test]
    fn stuck_source_repeats_so_the_continuous_test_sees_it() {
        // No counter or state is mixed in: a constant source gives equal blocks, which the
        // continuous test of em_app's RngCell rejects.
        let mut a = [0u8; 16];
        let mut b = [0u8; 16];
        let stuck = |r: &mut [u8; RAW]| {
            r.fill(0x5A);
            true
        };
        condition(&mut a, stuck).expect("runs");
        condition(&mut b, stuck).expect("runs");
        assert_eq!(a, b);
        // But the output is not the raw value itself.
        assert_ne!(a, [0x5A; 16]);
    }

    const GOOD: Setup = Setup {
        wifi_clk_en: 1 << 15,
        dig_clk8m_en: true,
        force_xpd_sar: 3,
        saradc_timer_en: true,
        sar_test: 0x1D,
    };

    #[test]
    fn the_entropy_setup_is_accepted() {
        assert!(setup_ok(&GOOD));
        // Other bits of the clock register and above the test bits do not matter.
        assert!(setup_ok(&Setup {
            wifi_clk_en: u32::MAX,
            sar_test: 0xFD,
            ..GOOD
        }));
    }

    #[test]
    fn any_missing_part_of_the_setup_is_rejected() {
        let bad = [
            Setup {
                wifi_clk_en: !(1 << 15),
                ..GOOD
            },
            Setup {
                dig_clk8m_en: false,
                ..GOOD
            },
            Setup {
                force_xpd_sar: 0,
                ..GOOD
            },
            Setup {
                force_xpd_sar: 2,
                ..GOOD
            },
            Setup {
                saradc_timer_en: false,
                ..GOOD
            },
        ];
        for s in bad {
            assert!(!setup_ok(&s), "{s:?}");
        }
        // Each analog test switch: ENCAL_REF, ENT_RTC, ENT_TSENS cleared; DTEST_RTC 0, 2, 3.
        for t in [0x0D, 0x15, 0x19, 0x1C, 0x1E, 0x1F, 0x00] {
            assert!(
                !setup_ok(&Setup {
                    sar_test: t,
                    ..GOOD
                }),
                "{t:#x}"
            );
        }
    }

    #[test]
    fn repetition_count_allows_short_runs() {
        let mut r = RepetitionCount::new();
        for w in [1, 1, 1, 2, 2, 2, 1, 1, 1] {
            assert!(r.feed(w));
        }
    }

    #[test]
    fn repetition_count_rejects_the_cutoff_run() {
        let mut r = RepetitionCount::new();
        for _ in 1..RCT_CUTOFF {
            assert!(r.feed(7));
        }
        assert!(!r.feed(7));
        // A new value restarts the count.
        assert!(r.feed(8));
    }

    #[test]
    fn repetition_count_spans_blocks() {
        let mut r = RepetitionCount::new();
        let mut raw = [0u8; RAW];
        for (i, w) in raw.chunks_mut(4).enumerate() {
            w.copy_from_slice(&(i as u32).to_le_bytes());
        }
        // The last two words of the block equal: a run of 2.
        let n = RAW / 4;
        raw[(n - 1) * 4..].copy_from_slice(&((n - 2) as u32).to_le_bytes());
        assert!(r.feed_block(&raw));
        // Two more of the same at the next block's start reach the cutoff of 4.
        assert!(r.feed((n - 2) as u32));
        assert!(!r.feed((n - 2) as u32));
    }

    #[test]
    fn a_stuck_block_fails_the_repetition_count() {
        let mut r = RepetitionCount::new();
        assert!(!r.feed_block(&[0x5A; RAW]));
    }

    #[test]
    fn counting_raw_block_passes() {
        let mut c = Counter::new();
        let mut raw = [0u8; RAW];
        let mut r = RepetitionCount::new();
        for _ in 0..4 {
            c.draw(&mut raw);
            assert!(r.feed_block(&raw));
        }
    }
}
