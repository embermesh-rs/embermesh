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
//! The T-Deck (feature `tdeck-ui`) borrows ADC1 for its battery reading (`chip::adc1_oneshot`):
//! in one critical section it saves the registers it changes, converts the battery pad, writes
//! them back and reads them back, then reports to `LendState` with the time it gave ADC1 back and
//! how long it had it. The next block draw first waits until at least that long (and at least
//! `LEND_SETTLE_MIN_US`) has passed since the return, so the source has run undisturbed for as
//! long as it was disturbed, then reads one raw block and throws it away
//! (`AfterLend::DiscardFirst`). If the registers did not read back as saved, the draw is an
//! entropy fault: the node records it and resets (`AfterLend::Fault`).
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

/// The shortest wait after a lend before the next block is drawn, in µs.
#[cfg(any(test, feature = "tdeck-ui"))]
pub(crate) const LEND_SETTLE_MIN_US: u64 = 1000;

/// What a block draw does after ADC1 was lent to a one-shot reading (feature `tdeck-ui`,
/// `chip::adc1_oneshot`).
#[cfg(any(test, feature = "tdeck-ui"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AfterLend {
    /// Nothing was lent since the last draw: draw as usual.
    Draw,
    /// ADC1 came back too recently: draw nothing yet, wait until this time (µs since boot) and
    /// ask again.
    WaitUntil(u64),
    /// ADC1 came back with the entropy setup verified and the source has run undisturbed for at
    /// least as long as it was lent: read one raw block and throw it away first.
    DiscardFirst,
    /// ADC1 came back with its registers not as they were: the draw fails, which is an entropy
    /// fault: the node records it and resets (the reading itself resets the node right after its
    /// critical section, so in practice no draw gets here).
    Fault,
}

/// The state between the one-shot readings and the draws. Both sides use it inside their
/// critical section.
#[cfg(any(test, feature = "tdeck-ui"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LendState {
    /// Nothing lent since the last draw.
    Idle,
    /// ADC1 came back verified; draws wait until `ready_us` (µs since boot), then discard.
    Returned {
        /// When the source has run undisturbed for as long as it was lent.
        ready_us: u64,
    },
    /// ADC1 came back with its registers not as they were. Never left.
    Broken,
}

#[cfg(any(test, feature = "tdeck-ui"))]
impl LendState {
    /// ADC1 came back from a reading at `now_us` after `lent_us`; `ok`: its registers and the
    /// entropy setup read back as they were. The wait runs at least `max(lent_us,
    /// LEND_SETTLE_MIN_US)` from now; a wait still pending is never shortened. A broken state
    /// stays broken.
    pub(crate) fn returned(&mut self, ok: bool, now_us: u64, lent_us: u64) {
        let ready = now_us.saturating_add(lent_us.max(LEND_SETTLE_MIN_US));
        *self = match (*self, ok) {
            (Self::Broken, _) | (_, false) => Self::Broken,
            (Self::Returned { ready_us }, true) => Self::Returned {
                ready_us: ready_us.max(ready),
            },
            (Self::Idle, true) => Self::Returned { ready_us: ready },
        };
    }

    /// What the next block draw at `now_us` does; once the wait is over a discard is owed once.
    pub(crate) fn before_draw(&mut self, now_us: u64) -> AfterLend {
        match *self {
            Self::Idle => AfterLend::Draw,
            Self::Returned { ready_us } if now_us < ready_us => AfterLend::WaitUntil(ready_us),
            Self::Returned { .. } => {
                *self = Self::Idle;
                AfterLend::DiscardFirst
            }
            Self::Broken => AfterLend::Fault,
        }
    }
}

/// Whether the entropy setup `after` a lend is `before` in every part [`setup_ok`] checks (and is
/// still the entropy setup). Bits [`setup_ok`] does not look at may change on their own (other
/// clock enables in `WIFI_CLK_EN`, the bits above the test switches), so they are not compared.
#[cfg(any(test, feature = "tdeck-ui"))]
pub(crate) const fn setup_kept(before: &Setup, after: &Setup) -> bool {
    setup_ok(after)
        && before.wifi_clk_en & (1 << 15) == after.wifi_clk_en & (1 << 15)
        && before.dig_clk8m_en == after.dig_clk8m_en
        && before.force_xpd_sar == after.force_xpd_sar
        && before.saradc_timer_en == after.saradc_timer_en
        && before.sar_test & SAR_TEST_MASK == after.sar_test & SAR_TEST_MASK
}

#[cfg(target_os = "none")]
pub use hw::EspEntropy;
#[cfg(all(target_os = "none", feature = "tdeck-ui"))]
pub(crate) use hw::{lend, read_setup};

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
    pub(crate) fn read_setup() -> Setup {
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

    /// ADC1 lent to a one-shot reading and given back (`chip::adc1_oneshot`).
    #[cfg(feature = "tdeck-ui")]
    static LEND: embassy_sync::blocking_mutex::Mutex<
        embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex,
        core::cell::Cell<super::LendState>,
    > = embassy_sync::blocking_mutex::Mutex::new(core::cell::Cell::new(super::LendState::Idle));

    /// Microseconds since boot (the clock the lend's wait runs on).
    #[cfg(feature = "tdeck-ui")]
    fn now_us() -> u64 {
        esp_hal::time::Instant::now()
            .duration_since_epoch()
            .as_micros()
    }

    /// Records that ADC1 came back from a one-shot reading after `lent_us`; `ok`: its registers
    /// and the entropy setup read back as they were. Call inside the reading's critical section,
    /// after the restore: the next block draw then waits until the source has run undisturbed for
    /// at least as long, and throws one raw block away first; or (not `ok`) fails, and the node
    /// resets.
    #[cfg(feature = "tdeck-ui")]
    pub(crate) fn lend(ok: bool, lent_us: u64) {
        let now = now_us();
        LEND.lock(|c| {
            let mut s = c.get();
            s.returned(ok, now, lent_us);
            c.set(s);
        });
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
            #[cfg(not(feature = "tdeck-ui"))]
            let drawn = condition(dest, |raw| {
                CriticalSectionMutex::new(()).lock(|_| {
                    if !TrngSource::is_enabled() || !setup_ok(&read_setup()) {
                        return false;
                    }
                    trng.read(raw);
                    setup_ok(&read_setup()) && rct.feed_block(raw)
                })
            });
            // The T-Deck lends ADC1 to its battery reading: after a lend the draw waits (with
            // interrupts on) until the source has run undisturbed for as long as it was lent,
            // then throws one raw block away; the check is repeated inside the critical section,
            // so a lend that slips in during the wait is waited out too.
            #[cfg(feature = "tdeck-ui")]
            let drawn = condition(dest, |raw| {
                loop {
                    let step = CriticalSectionMutex::new(()).lock(|_| {
                        if !TrngSource::is_enabled() || !setup_ok(&read_setup()) {
                            return Err(false);
                        }
                        let after = LEND.lock(|c| {
                            let mut s = c.get();
                            let a = s.before_draw(now_us());
                            c.set(s);
                            a
                        });
                        match after {
                            super::AfterLend::Draw => {}
                            super::AfterLend::WaitUntil(t) => return Ok(t),
                            super::AfterLend::DiscardFirst => trng.read(raw),
                            super::AfterLend::Fault => return Err(false),
                        }
                        trng.read(raw);
                        Err(setup_ok(&read_setup()) && rct.feed_block(raw))
                    });
                    match step {
                        Err(done) => break done,
                        Ok(until) => {
                            while now_us() < until {
                                core::hint::spin_loop();
                            }
                        }
                    }
                }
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
    fn nothing_lent_draws_as_usual() {
        let mut s = LendState::Idle;
        assert_eq!(s.before_draw(0), AfterLend::Draw);
        assert_eq!(s.before_draw(u64::MAX), AfterLend::Draw);
    }

    #[test]
    fn a_good_lend_waits_its_own_length_then_discards_once() {
        let mut s = LendState::Idle;
        // A 5 ms lend given back at t = 10 s: nothing is drawn before 10.005 s.
        s.returned(true, 10_000_000, 5_000);
        assert_eq!(s.before_draw(10_000_000), AfterLend::WaitUntil(10_005_000));
        assert_eq!(s.before_draw(10_004_999), AfterLend::WaitUntil(10_005_000));
        assert_eq!(s.before_draw(10_005_000), AfterLend::DiscardFirst);
        assert_eq!(s.before_draw(10_005_000), AfterLend::Draw);
    }

    #[test]
    fn a_short_lend_still_waits_the_minimum() {
        let mut s = LendState::Idle;
        // The real lend takes about 210 us; the wait is the 1 ms floor.
        s.returned(true, 1_000, 210);
        assert_eq!(
            s.before_draw(1_000),
            AfterLend::WaitUntil(1_000 + LEND_SETTLE_MIN_US)
        );
        assert_eq!(s.before_draw(1_999), AfterLend::WaitUntil(2_000));
        assert_eq!(s.before_draw(2_000), AfterLend::DiscardFirst);
        assert_eq!(s.before_draw(2_000), AfterLend::Draw);
    }

    #[test]
    fn a_second_lend_extends_the_wait_and_owes_one_discard() {
        let mut s = LendState::Idle;
        s.returned(true, 0, 3_000);
        s.returned(true, 500, 200);
        // The later of 0 + 3 ms and 0.5 ms + 1 ms.
        assert_eq!(s.before_draw(2_999), AfterLend::WaitUntil(3_000));
        s.returned(true, 2_900, 2_000);
        assert_eq!(s.before_draw(3_000), AfterLend::WaitUntil(4_900));
        assert_eq!(s.before_draw(4_900), AfterLend::DiscardFirst);
        assert_eq!(s.before_draw(4_900), AfterLend::Draw);
        // A wait still pending is never shortened by a shorter lend.
        let mut s = LendState::Idle;
        s.returned(true, 0, 50_000);
        s.returned(true, 10, 1);
        assert_eq!(s.before_draw(49_999), AfterLend::WaitUntil(50_000));
    }

    #[test]
    fn the_wait_does_not_overflow() {
        let mut s = LendState::Idle;
        s.returned(true, u64::MAX - 10, u64::MAX);
        assert_eq!(s.before_draw(u64::MAX - 1), AfterLend::WaitUntil(u64::MAX));
        assert_eq!(s.before_draw(u64::MAX), AfterLend::DiscardFirst);
    }

    #[test]
    fn a_bad_lend_fails_every_later_draw() {
        let mut s = LendState::Idle;
        s.returned(false, 0, 200);
        for t in [0, 1_000_000, u64::MAX] {
            assert_eq!(s.before_draw(t), AfterLend::Fault);
        }
        // A later good reading does not clear it.
        s.returned(true, 5, 200);
        assert_eq!(s.before_draw(u64::MAX), AfterLend::Fault);
        // Nor does a pending wait protect from it.
        let mut s = LendState::Idle;
        s.returned(true, 0, 200);
        s.returned(false, 10, 200);
        assert_eq!(s.before_draw(0), AfterLend::Fault);
    }

    #[test]
    fn setup_kept_compares_only_what_setup_ok_checks() {
        assert!(setup_kept(&GOOD, &GOOD));
        // Other clock enables and the bits above the test switches may differ.
        let other = Setup {
            wifi_clk_en: GOOD.wifi_clk_en | 0x0000_00FF,
            sar_test: GOOD.sar_test | 0xC0,
            ..GOOD
        };
        assert!(setup_kept(&GOOD, &other));
        // Any checked part that changed, or a broken setup afterwards, is not kept.
        for bad in [
            Setup {
                wifi_clk_en: 0,
                ..GOOD
            },
            Setup {
                dig_clk8m_en: false,
                ..GOOD
            },
            Setup {
                force_xpd_sar: 1,
                ..GOOD
            },
            Setup {
                saradc_timer_en: false,
                ..GOOD
            },
            Setup {
                sar_test: 0x19,
                ..GOOD
            },
        ] {
            assert!(!setup_kept(&GOOD, &bad), "{bad:?}");
        }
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
