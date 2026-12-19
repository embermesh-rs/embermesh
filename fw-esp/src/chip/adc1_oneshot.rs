//! One-shot readings of an ADC1 pad while the entropy source holds ADC1 (the T-Deck's battery
//! divider on GPIO4, ADC1 channel 3, with feature `tdeck-ui`; the Heltec boards' on GPIO1,
//! channel 0, `chip::battery`).
//!
//! The entropy source (`rng`, esp-hal's `TrngSource`) owns ADC1 for the whole run: the digital
//! controller samples it continuously (`SENS.SAR_MEAS1_MUX.SAR1_DIG_FORCE`, the SAR timer), and
//! the SAR test inputs on the analog I2C bus (register 7: `ADC_SAR1_ENCAL_REF`, `ADC_SAR_ENT_RTC`,
//! `ADC_SAR_ENT_TSENS`, `ADC_SAR_DTEST_RTC`) connect internal nodes instead of a pad. A reading
//! here borrows ADC1 for well under a millisecond, in one critical section (no RNG draw, no other
//! analog I2C user and no interrupt can run in between; the firmware never starts the second
//! core):
//!
//! 1. reads the entropy setup back (`rng`'s check) and gives up, changing nothing, unless it is
//!    the full entropy setup;
//! 2. saves every register it is about to change ([`Regs`]: five `SENS` registers and analog I2C
//!    registers 0, 1, 2 and 7 of the SAR ADC block);
//! 3. switches ADC1 to the RTC controller for a one-shot conversion of one pad ([`oneshot`]: the
//!    ESP-IDF / esp-hal RTC one-shot setup, with the eFuse initial code and 11 dB attenuation on
//!    that channel, the test inputs off). The test inputs go off before the pad is selected, and
//!    on the way back the pad is deselected before they come back on: with both on, the internal
//!    reference drives the pad (measured: the divider node then takes many conversions to
//!    recover);
//! 4. converts once to settle the input, then once per output sample, each conversion bounded to
//!    [`CONVERT_MAX_US`] (a stuck ADC ends the reading early, with no result, and the restore
//!    runs as usual);
//! 5. writes the saved values back, reads everything back and compares it with what was saved
//!    ([`restored`], which ignores only the read-only result and done bits), writing once more if
//!    it differs; reads the entropy setup back again and checks that every part `rng`'s check
//!    looks at is as in step 1 (`rng::setup_kept`);
//! 6. tells `rng` that ADC1 was lent and for how long (`rng::lend`): the next block draw waits
//!    until the source has run undisturbed for at least as long as the lend (at least 1 ms), then
//!    reads and throws away one raw block. If step 5 still found a difference, the reading
//!    records a marker in RTC RAM and calls `em_app::entropy_fault`: the node resets, and every
//!    draw until then fails. After that reset the marker turns the battery reading off
//!    ([`lend_faulted`]) until the next power-on reset (a wake from the firmware's deep-sleep
//!    power-off keeps it), so a hardware quirk costs the battery reading, not the node.
//!
//! The calibration ([`Calibration`]) is esp-hal's curve fitting for the ESP32-S3 (ESP-IDF's
//! `adc_cali_curve_fitting`): the eFuse initial code is programmed into the ADC, the eFuse
//! reference point gives the gain, and a polynomial removes the remaining error. Chips without the
//! eFuse calibration (block version 0) give no reading: esp-hal's fallback calibrates against
//! internal references, which would change more of the ADC than this module restores.
//!
//! The register model and the calibration are plain code at the top of this file, so the host
//! tests compile them; the register access is in `hw`.

/// `SENS.SAR_MEAS1_CTRL2`: the result (15..0) and done flag (16), read-only.
pub(crate) const CTRL2_STATUS: u32 = 0x1_FFFF;
/// `SENS.SAR_MEAS1_CTRL2.MEAS1_START_SAR`.
pub(crate) const CTRL2_START_SAR: u32 = 1 << 17;
/// `SENS.SAR_MEAS1_CTRL2.MEAS1_START_FORCE`: the RTC controller starts conversions.
pub(crate) const CTRL2_START_FORCE: u32 = 1 << 18;
/// `SENS.SAR_MEAS1_CTRL2.SAR1_EN_PAD`: the channel bit mask (12 bits from bit 19).
pub(crate) const CTRL2_EN_PAD_SHIFT: u32 = 19;
pub(crate) const CTRL2_EN_PAD: u32 = 0xFFF << CTRL2_EN_PAD_SHIFT;
/// `SENS.SAR_MEAS1_CTRL2.SAR1_EN_PAD_FORCE`: the RTC controller picks the channel.
pub(crate) const CTRL2_EN_PAD_FORCE: u32 = 1 << 31;
/// `SENS.SAR_MEAS1_MUX.SAR1_DIG_FORCE`: ADC1 belongs to the digital controller.
pub(crate) const MUX_DIG_FORCE: u32 = 1 << 31;
/// `SENS.SAR_PERI_CLK_GATE_CONF.SARADC_CLK_EN`.
pub(crate) const GATE_SARADC_CLK_EN: u32 = 1 << 30;
/// `SENS.SAR_POWER_XPD_SAR`: `FORCE_XPD_SAR` (30..29, 3 = forced on) and `SARCLK_EN` (31).
pub(crate) const XPD_FORCE_ON: u32 = 0b11 << 29;
pub(crate) const XPD_SARCLK_EN: u32 = 1 << 31;
/// `SENS.SAR_ATTEN1`: 2 bits per channel; 3 is 11 dB (about 0 to 3.1 V on the ESP32-S3).
pub(crate) const ATTEN_11DB: u32 = 0b11;

/// The analog I2C registers saved, by index into [`Regs::i2c`]: 0 and 1 hold ADC1's initial
/// code (12 bits: register 0 the low byte, register 1 bits 3..0 the high nibble), 2 its `DREF`
/// (bits 6..4), 7 the test inputs.
pub(crate) const I2C_REGS: [u8; 4] = [0, 1, 2, 7];
/// Register 1: the initial code's high nibble.
pub(crate) const I2C_INIT_HIGH: u8 = 0x0F;
/// Register 2: `ADC_SAR1_DREF`, and the value ESP-IDF's `adc_ll_calibration_init` writes.
pub(crate) const I2C_DREF: u8 = 0b111 << 4;
pub(crate) const I2C_DREF_CAL: u8 = 4 << 4;
/// Register 7: `ADC_SAR1_ENCAL_GND` (5), `ADC_SAR1_ENCAL_REF` (4), `ADC_SAR_ENT_RTC` (3),
/// `ADC_SAR_ENT_TSENS` (2), `ADC_SAR_DTEST_RTC` (1..0): all off connects ADC1 to its pad. This
/// also clears `ADC_SAR1_ENCAL_GND` (bit 5), which the entropy setup does not use (it is 0 there,
/// and a 1 would ground ADC1's input); like every other bit of the register, it is restored to
/// its saved value afterwards.
pub(crate) const I2C_TEST_ADC1: u8 = 0b11_1111;

/// ADC1's channels on the ESP32-S3 (GPIO1..GPIO10).
pub(crate) const ADC1_CHANNELS: u8 = 10;

/// The registers a reading changes, as read from (or written to) the hardware.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Regs {
    /// `SENS.SAR_MEAS1_MUX`.
    pub meas1_mux: u32,
    /// `SENS.SAR_MEAS1_CTRL2`.
    pub meas1_ctrl2: u32,
    /// `SENS.SAR_ATTEN1`.
    pub atten1: u32,
    /// `SENS.SAR_PERI_CLK_GATE_CONF`.
    pub peri_clk_gate: u32,
    /// `SENS.SAR_POWER_XPD_SAR`.
    pub power_xpd_sar: u32,
    /// Analog I2C registers [`I2C_REGS`] of the SAR ADC block.
    pub i2c: [u8; 4],
}

impl Regs {
    /// `self` without the read-only result and done bits, which every conversion changes.
    pub(crate) const fn without_status(&self) -> Self {
        Self {
            meas1_ctrl2: self.meas1_ctrl2 & !CTRL2_STATUS,
            ..*self
        }
    }
}

/// Whether `after` (read back once the saved values were written) is the state `before` was
/// saved in: every bit, except the read-only result and done bits.
pub(crate) fn restored(before: &Regs, after: &Regs) -> bool {
    before.without_status() == after.without_status()
}

/// The registers for a one-shot conversion of ADC1 channel `channel` (below
/// [`ADC1_CHANNELS`]) at 11 dB with initial code `init_code` (12 bits), from the `saved` state:
/// the RTC controller owns ADC1 and starts it, only `channel` is selected, the SAR's clocks are
/// on and it is forced on, the test inputs are off, `DREF` and the initial code are the
/// calibration's. Every other bit keeps its saved value; the start bit is clear (the conversion
/// sets it).
pub(crate) fn oneshot(saved: &Regs, channel: u8, init_code: u16) -> Regs {
    debug_assert!(channel < ADC1_CHANNELS && init_code <= 0xFFF);
    let ch = u32::from(channel % ADC1_CHANNELS);
    let atten_shift = 2 * ch;
    let [high, low] = (init_code & 0xFFF).to_be_bytes();
    // Register 0 is the initial code's low byte in full: its saved value is not needed here.
    let [_, r1, r2, r7] = saved.i2c;
    Regs {
        meas1_mux: saved.meas1_mux & !MUX_DIG_FORCE,
        meas1_ctrl2: (saved.meas1_ctrl2 & !(CTRL2_EN_PAD | CTRL2_START_SAR | CTRL2_STATUS))
            | CTRL2_START_FORCE
            | CTRL2_EN_PAD_FORCE
            | (1 << (CTRL2_EN_PAD_SHIFT + ch)),
        atten1: (saved.atten1 & !(0b11 << atten_shift)) | (ATTEN_11DB << atten_shift),
        peri_clk_gate: saved.peri_clk_gate | GATE_SARADC_CLK_EN,
        power_xpd_sar: saved.power_xpd_sar | XPD_FORCE_ON | XPD_SARCLK_EN,
        i2c: [
            low,
            (r1 & !I2C_INIT_HIGH) | high,
            (r2 & !I2C_DREF) | I2C_DREF_CAL,
            r7 & !I2C_TEST_ADC1,
        ],
    }
}

/// Fixed-point scale of the error polynomial's coefficients (52 fractional bits, as esp-hal).
const COEFF_SCALE: f64 = (1u64 << 52) as f64;

/// The error polynomial of ADC1 at 11 dB, constant term first: ESP-IDF's
/// `esp32s3/curve_fitting_coefficients.c` (`adc1_error_coef_atten`, atten 3), as esp-hal's
/// `CURVES_COEFFS1`.
const ERR_COEFFS_11DB: [i64; 5] = [
    (-0.644403418269478 * COEFF_SCALE) as i64,
    (-0.0644334888647536 * COEFF_SCALE) as i64,
    (0.0001297891447611 * COEFF_SCALE) as i64,
    (-0.0000000707697180 * COEFF_SCALE) as i64,
    (0.0000000000135150 * COEFF_SCALE) as i64,
];

/// The gain's fixed-point scale (16 fractional bits, as esp-hal's line fitting).
const GAIN_SCALE: u32 = 1 << 16;

/// The highest line value (mV) the error polynomial is evaluated at.
const MAX_LINE_MV: u64 = 4095;

/// ADC1's calibration at 11 dB from the eFuse.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Calibration {
    /// The initial code programmed into the ADC (the raw value at 0 V), 12 bits.
    pub init_code: u16,
    /// mV per raw step, with [`GAIN_SCALE`] fractional bits.
    gain: u32,
}

impl Calibration {
    /// The calibration from the eFuse values esp-hal reads (`rtc_calib_init_code`,
    /// `rtc_calib_cal_code`, `rtc_calib_cal_mv`): `None` when the chip has none (either is
    /// `None`), or the values cannot be right (an initial code above 12 bits, a zero reference
    /// code or voltage).
    pub(crate) fn from_efuse(
        init_code: Option<u16>,
        cal_code: Option<u16>,
        cal_mv: u16,
    ) -> Option<Self> {
        let init_code = init_code.filter(|&c| c <= 0xFFF)?;
        let cal_code = cal_code.filter(|&c| c != 0)?;
        if cal_mv == 0 {
            return None;
        }
        Some(Self {
            init_code,
            gain: u32::from(cal_mv) * GAIN_SCALE / u32::from(cal_code),
        })
    }

    /// The pad voltage in mV for raw reading `raw` (12 bits): the line through the reference
    /// point, less the polynomial's error estimate (esp-hal's `AdcCalCurve::adc_val`).
    pub(crate) fn pad_mv(&self, raw: u16) -> u16 {
        let line = u64::from(raw & 0xFFF) * u64::from(self.gain) / u64::from(GAIN_SCALE);
        // The pad range at 11 dB ends near 3.1 V: a line value above [`MAX_LINE_MV`] only comes
        // from a broken reference point, and capping it keeps the polynomial inside i64.
        let x = line.min(MAX_LINE_MV) as i64;
        if x == 0 {
            return 0;
        }
        let poly = ERR_COEFFS_11DB
            .iter()
            .rev()
            .fold(0i64, |acc, &c| acc * x + c);
        let err = poly / (1i64 << 52);
        (x - err).clamp(0, i64::from(u16::MAX)) as u16
    }
}

/// The longest one conversion may take, waiting for ADC1 to be idle included, before the reading
/// is given up (measured: about 22 µs each). Interrupts are off meanwhile.
pub(crate) const CONVERT_MAX_US: u64 = 50;
// Room for a normal conversion, and a whole reading (a settling conversion and 8 samples) stays
// under a millisecond even when every conversion runs to the bound.
const _: () = assert!(CONVERT_MAX_US >= 30 && CONVERT_MAX_US * 9 < 1000);

#[cfg(target_os = "none")]
pub(crate) use hw::efuse_calibration;
#[cfg(all(target_os = "none", feature = "pa-fan"))]
pub(crate) use hw::record_lend_fault;
#[cfg(target_os = "none")]
pub use hw::{ReadError, lend_faulted, read_channel};

#[cfg(target_os = "none")]
mod hw {
    use embassy_sync::blocking_mutex::CriticalSectionMutex;
    use esp_hal::peripherals::SENS;
    use esp_hal::rng::TrngSource;

    use super::{CONVERT_MAX_US, I2C_REGS, Regs, oneshot, restored};
    use crate::chip::rng;

    /// The eFuse calibration of ADC1 at 11 dB, `None` on a chip without one.
    pub(crate) fn efuse_calibration() -> Option<super::Calibration> {
        use esp_hal::analog::adc::Attenuation;
        use esp_hal::efuse::{
            AdcCalibUnit, rtc_calib_cal_code, rtc_calib_cal_mv, rtc_calib_init_code,
        };
        super::Calibration::from_efuse(
            rtc_calib_init_code(AdcCalibUnit::ADC1, Attenuation::_11dB),
            rtc_calib_cal_code(AdcCalibUnit::ADC1, Attenuation::_11dB),
            rtc_calib_cal_mv(AdcCalibUnit::ADC1, Attenuation::_11dB),
        )
    }

    /// The RTC RAM word that says a lend could not be put back (its magic; any other value is no
    /// marker).
    const LEND_FAULT_MAGIC: u32 = 0xADC1_FA17;

    /// Set to [`LEND_FAULT_MAGIC`] just before a lend that could not be put back resets the node.
    /// `persistent` RTC fast memory: neither the startup code nor a reset touches it, so it is
    /// kept across that reset, and across a deep sleep (the firmware's power-off). It is not
    /// zeroed at power-on either: it then holds whatever the RAM came up with, which matches the
    /// magic with a chance of about 2^-32. [`lend_faulted`] therefore clears it after a power-on
    /// reset. Only touched through the volatile accesses in [`lend_fault_word`].
    #[allow(unsafe_code)] // `ram` places it with `#[unsafe(link_section)]`.
    #[esp_hal::ram(unstable(rtc_fast, persistent))]
    static mut LEND_FAULT: u32 = 0;

    /// Reads the marker word, and, if `new` is given, replaces it.
    #[allow(unsafe_code)] // Volatile access to the RTC RAM word, see the SAFETY comment.
    fn lend_fault_word(new: Option<u32>) -> u32 {
        let p = &raw mut LEND_FAULT;
        // SAFETY: `p` points at the aligned `u32` static `LEND_FAULT` in RTC fast memory, which
        // is only accessed here (no references to it exist), on the one core this firmware runs.
        // Any bit pattern is a valid `u32`.
        unsafe {
            let old = p.read_volatile();
            if let Some(w) = new {
                p.write_volatile(w);
            }
            old
        }
    }

    /// Whether a lend could not be put back since the last power-on (the node reset for it then):
    /// the battery reading stays off until the next power-on. A power-on reset (power applied:
    /// the power switch, a battery or USB connected; the reset button reads the same) clears the
    /// marker; a wake from deep sleep
    /// (the firmware's `poweroff`, then the button) does not, nor does any other reset. Call once
    /// per boot, before the first reading.
    pub fn lend_faulted() -> bool {
        let power_on = esp_hal::system::reset_reason()
            .is_some_and(|r| r as u32 == crate::pure::esp_reset::code::POWERON);
        if power_on {
            lend_fault_word(Some(0));
            return false;
        }
        lend_fault_word(None) == LEND_FAULT_MAGIC
    }

    /// Records the marker of a lend that could not be put back, for a lend of the SAR ADC made
    /// elsewhere (`chip::adc2_oneshot`), before it calls `em_app::entropy_fault`: after the
    /// reset, [`lend_faulted`] keeps every reading that borrows from the entropy source off.
    #[cfg(feature = "pa-fan")]
    pub(crate) fn record_lend_fault() {
        lend_fault_word(Some(LEND_FAULT_MAGIC));
    }

    /// The SAR ADC's analog I2C block and its host id.
    const I2C_SAR_ADC: u8 = 0x69;
    const I2C_SAR_ADC_HOSTID: u8 = 1;

    #[allow(unsafe_code)] // The ROM's analog I2C routines (esp-hal declares the same two).
    unsafe extern "C" {
        /// ROM: reads register `reg_add` of analog I2C block `block`.
        fn esp_rom_regi2c_read(block: u8, block_hostid: u8, reg_add: u8) -> u8;
        /// ROM: writes register `reg_add` of analog I2C block `block`.
        fn rom_i2c_writeReg(block: u8, block_hostid: u8, reg_add: u8, indata: u8);
    }

    /// Why no reading was taken.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum ReadError {
        /// The entropy setup was not in place: nothing was changed.
        SetupNotReady,
        /// ADC1 stayed busy or never finished a conversion; the state was restored.
        Timeout,
    }

    /// Reads the registers a reading changes. Call inside a critical section.
    #[allow(unsafe_code)] // ROM calls, see the SAFETY comment.
    fn read_regs() -> Regs {
        let sens = SENS::regs();
        // SAFETY: the ESP32-S3 ROM routine esp-hal itself uses, on the SAR ADC block, its host id
        // and registers of that block. It only reads; the caller's critical section keeps the
        // other users of the bus (the temperature reading, `rng`'s check, the radio stack) out.
        let i2c =
            I2C_REGS.map(|r| unsafe { esp_rom_regi2c_read(I2C_SAR_ADC, I2C_SAR_ADC_HOSTID, r) });
        Regs {
            meas1_mux: sens.sar_meas1_mux().read().bits(),
            meas1_ctrl2: sens.sar_meas1_ctrl2().read().bits(),
            atten1: sens.sar_atten1().read().bits(),
            peri_clk_gate: sens.sar_peri_clk_gate_conf().read().bits(),
            power_xpd_sar: sens.sar_power_xpd_sar().read().bits(),
            i2c,
        }
    }

    /// Which group of registers [`write_regs`] writes first.
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Order {
        /// Lending: the test inputs go off before the pad is selected.
        AnalogFirst,
        /// Giving back: the pad is deselected before the test inputs come back on.
        SensFirst,
    }

    /// Writes `r` to the hardware in `order`. The test inputs on the analog I2C bus and the pad
    /// selection in `SENS` are never on together: the internal reference would then drive the
    /// pad's node (the battery divider), which recovers only slowly. Call inside a critical
    /// section.
    fn write_regs(r: &Regs, order: Order) {
        if order == Order::AnalogFirst {
            write_analog(r);
        }
        write_sens(r, order);
        if order == Order::SensFirst {
            write_analog(r);
        }
    }

    /// Writes the analog I2C registers of `r`.
    #[allow(unsafe_code)] // ROM calls, see the SAFETY comment.
    fn write_analog(r: &Regs) {
        for (&reg, &v) in I2C_REGS.iter().zip(r.i2c.iter()) {
            // SAFETY: as in `read_regs`; the value is one read from this register (saved), or
            // that value with only the fields `oneshot` documents changed.
            unsafe { rom_i2c_writeReg(I2C_SAR_ADC, I2C_SAR_ADC_HOSTID, reg, v) };
        }
    }

    /// Writes the `SENS` registers of `r`: lending, power and clocks first and the channel and
    /// controller selection last; giving back, the reverse.
    #[allow(unsafe_code)] // Whole-register writes, see the SAFETY comment.
    fn write_sens(r: &Regs, order: Order) {
        let sens = SENS::regs();
        // SAFETY (all five): each value is the register's own saved contents, or those contents
        // with only the fields `oneshot` documents changed to values ESP-IDF and esp-hal write
        // for an RTC one-shot conversion. Bits that are read-only ignore the write.
        match order {
            Order::AnalogFirst => {
                sens.sar_power_xpd_sar()
                    .write(|w| unsafe { w.bits(r.power_xpd_sar) });
                sens.sar_peri_clk_gate_conf()
                    .write(|w| unsafe { w.bits(r.peri_clk_gate) });
                sens.sar_atten1().write(|w| unsafe { w.bits(r.atten1) });
                sens.sar_meas1_ctrl2()
                    .write(|w| unsafe { w.bits(r.meas1_ctrl2) });
                sens.sar_meas1_mux()
                    .write(|w| unsafe { w.bits(r.meas1_mux) });
            }
            Order::SensFirst => {
                // The controller back to the digital side first, then the channel and the
                // attenuation, then power and clocks.
                sens.sar_meas1_mux()
                    .write(|w| unsafe { w.bits(r.meas1_mux) });
                sens.sar_meas1_ctrl2()
                    .write(|w| unsafe { w.bits(r.meas1_ctrl2) });
                sens.sar_atten1().write(|w| unsafe { w.bits(r.atten1) });
                sens.sar_peri_clk_gate_conf()
                    .write(|w| unsafe { w.bits(r.peri_clk_gate) });
                sens.sar_power_xpd_sar()
                    .write(|w| unsafe { w.bits(r.power_xpd_sar) });
            }
        }
    }

    /// One RTC conversion of the selected channel (esp-hal's `start_sample` and `read_blocking`):
    /// the raw value, or `None` if ADC1 did not become idle and finish within [`CONVERT_MAX_US`].
    fn convert() -> Option<u16> {
        let sens = SENS::regs();
        let ctrl2 = sens.sar_meas1_ctrl2();
        let t0 = esp_hal::time::Instant::now();
        let late = || t0.elapsed().as_micros() > CONVERT_MAX_US;
        ctrl2.modify(|_, w| w.meas1_start_sar().clear_bit());
        while sens
            .sar_slave_addr1()
            .read()
            .sar_saradc_meas_status()
            .bits()
            != 0
        {
            if late() {
                return None;
            }
        }
        ctrl2.modify(|_, w| w.meas1_start_sar().set_bit());
        while !ctrl2.read().meas1_done_sar().bit_is_set() {
            if late() {
                ctrl2.modify(|_, w| w.meas1_start_sar().clear_bit());
                return None;
            }
        }
        let raw = ctrl2.read().meas1_data_sar().bits() & 0xFFF;
        ctrl2.modify(|_, w| w.meas1_start_sar().clear_bit());
        Some(raw)
    }

    /// Fills `out` with raw one-shot readings of ADC1 channel `channel` at 11 dB with initial
    /// code `init_code`, borrowing ADC1 from the entropy source for the time it takes (see the
    /// module notes). Returns the time ADC1 was borrowed, in µs.
    ///
    /// If the registers cannot be put back as they were, records the RTC RAM marker
    /// ([`lend_faulted`]) and calls `em_app::entropy_fault`: the node resets. Blocks with
    /// interrupts off for the reading (about 22 µs per sample, at most [`CONVERT_MAX_US`] each).
    /// Call from thread mode, never while holding a critical section.
    pub fn read_channel(channel: u8, init_code: u16, out: &mut [u16]) -> Result<u32, ReadError> {
        let (result, ok) = CriticalSectionMutex::new(()).lock(|_| {
            let setup = rng::read_setup();
            if !TrngSource::is_enabled() || !rng::setup_ok(&setup) {
                return (Err(ReadError::SetupNotReady), true);
            }
            let t0 = esp_hal::time::Instant::now();
            let saved = read_regs();
            write_regs(&oneshot(&saved, channel, init_code), Order::AnalogFirst);
            // The first conversion settles the sample capacitor on the pad; it is not used.
            let mut result = convert().map(|_| ()).ok_or(ReadError::Timeout);
            for slot in out.iter_mut() {
                if result.is_err() {
                    break;
                }
                match convert() {
                    Some(raw) => *slot = raw,
                    None => result = Err(ReadError::Timeout),
                }
            }
            write_regs(&saved, Order::SensFirst);
            let mut after = read_regs();
            if !restored(&saved, &after) {
                write_regs(&saved, Order::SensFirst);
                after = read_regs();
            }
            let ok = restored(&saved, &after) && rng::setup_kept(&setup, &rng::read_setup());
            let lent_us = t0.elapsed().as_micros();
            rng::lend(ok, lent_us);
            if !ok {
                lend_fault_word(Some(LEND_FAULT_MAGIC));
            }
            let us = u32::try_from(lent_us).unwrap_or(u32::MAX);
            (result.map(|()| us), ok)
        });
        if !ok {
            em_app::entropy_fault("entropy setup not restored after an ADC reading");
        }
        result
    }
}

#[cfg(all(test, not(target_os = "none")))]
mod tests {
    use super::*;

    /// A plausible saved state: what the entropy setup leaves (digital controller, all
    /// attenuations at reset, test inputs on), with some unrelated bits set everywhere.
    const SAVED: Regs = Regs {
        meas1_mux: MUX_DIG_FORCE | 0x0000_1234,
        meas1_ctrl2: 0x0001_0ABC,
        atten1: 0xFFFF_FFFF,
        peri_clk_gate: 0x8800_0000,
        power_xpd_sar: 0x6000_0000,
        i2c: [0x55, 0xA3, 0x8F, 0xC0 | 0x1D],
    };

    /// The register file as the hardware keeps it: a write leaves the read-only status bits.
    fn write(hw: &mut Regs, r: &Regs) {
        let status = hw.meas1_ctrl2 & CTRL2_STATUS;
        *hw = *r;
        hw.meas1_ctrl2 = (r.meas1_ctrl2 & !CTRL2_STATUS) | status;
    }

    #[test]
    fn oneshot_selects_only_the_channel_on_the_rtc_controller() {
        let r = oneshot(&SAVED, 3, 0x9C4);
        assert_eq!(r.meas1_mux & MUX_DIG_FORCE, 0);
        assert_eq!(
            r.meas1_mux & !MUX_DIG_FORCE,
            SAVED.meas1_mux & !MUX_DIG_FORCE
        );
        assert_eq!(r.meas1_ctrl2 & CTRL2_EN_PAD, 1 << (CTRL2_EN_PAD_SHIFT + 3));
        assert_ne!(r.meas1_ctrl2 & CTRL2_START_FORCE, 0);
        assert_ne!(r.meas1_ctrl2 & CTRL2_EN_PAD_FORCE, 0);
        assert_eq!(r.meas1_ctrl2 & CTRL2_START_SAR, 0);
        assert_eq!((r.atten1 >> 6) & 0b11, ATTEN_11DB);
        assert_eq!(r.power_xpd_sar & XPD_FORCE_ON, XPD_FORCE_ON);
        assert_ne!(r.power_xpd_sar & XPD_SARCLK_EN, 0);
        assert_ne!(r.peri_clk_gate & GATE_SARADC_CLK_EN, 0);
    }

    #[test]
    fn oneshot_programs_the_calibration_and_drops_the_test_inputs() {
        let r = oneshot(&SAVED, 3, 0x9C4);
        assert_eq!(r.i2c[0], 0xC4);
        // High nibble 9, the upper nibble of register 1 kept.
        assert_eq!(r.i2c[1], 0xA9);
        // DREF 4, the other bits of register 2 kept.
        assert_eq!(r.i2c[2], 0xCF);
        // Every ADC1 test input off, ADC2's (bits 7..6) kept.
        assert_eq!(r.i2c[3], 0xC0);
    }

    #[test]
    fn oneshot_changes_no_other_bit() {
        for channel in 0..ADC1_CHANNELS {
            for saved in [
                SAVED,
                Regs {
                    meas1_mux: 0,
                    meas1_ctrl2: 0,
                    atten1: 0,
                    peri_clk_gate: 0,
                    power_xpd_sar: 0,
                    i2c: [0; 4],
                },
                Regs {
                    meas1_mux: u32::MAX,
                    meas1_ctrl2: u32::MAX,
                    atten1: u32::MAX,
                    peri_clk_gate: u32::MAX,
                    power_xpd_sar: u32::MAX,
                    i2c: [0xFF; 4],
                },
            ] {
                let r = oneshot(&saved, channel, 0xFFF);
                let a = 0b11 << (2 * u32::from(channel));
                assert_eq!(r.meas1_mux | MUX_DIG_FORCE, saved.meas1_mux | MUX_DIG_FORCE);
                let ctrl2 = CTRL2_STATUS
                    | CTRL2_START_SAR
                    | CTRL2_START_FORCE
                    | CTRL2_EN_PAD
                    | CTRL2_EN_PAD_FORCE;
                assert_eq!(r.meas1_ctrl2 & !ctrl2, saved.meas1_ctrl2 & !ctrl2);
                assert_eq!(r.atten1 & !a, saved.atten1 & !a);
                assert_eq!(
                    r.peri_clk_gate & !GATE_SARADC_CLK_EN,
                    saved.peri_clk_gate & !GATE_SARADC_CLK_EN
                );
                let xpd = XPD_FORCE_ON | XPD_SARCLK_EN;
                assert_eq!(r.power_xpd_sar & !xpd, saved.power_xpd_sar & !xpd);
                assert_eq!(r.i2c[1] & !I2C_INIT_HIGH, saved.i2c[1] & !I2C_INIT_HIGH);
                assert_eq!(r.i2c[2] & !I2C_DREF, saved.i2c[2] & !I2C_DREF);
                assert_eq!(r.i2c[3] & !I2C_TEST_ADC1, saved.i2c[3] & !I2C_TEST_ADC1);
            }
        }
    }

    #[test]
    fn save_lend_restore_gives_back_every_bit() {
        let mut hw = SAVED;
        let saved = hw;
        write(&mut hw, &oneshot(&saved, 3, 0x9C4));
        assert!(!restored(&saved, &hw));
        // A conversion changes the result and done bits.
        hw.meas1_ctrl2 = (hw.meas1_ctrl2 & !CTRL2_STATUS) | 0x1_0777;
        write(&mut hw, &saved);
        assert!(restored(&saved, &hw));
        assert_eq!(hw.without_status(), saved.without_status());
        // The entropy setup's own fields are back.
        assert_ne!(hw.meas1_mux & MUX_DIG_FORCE, 0);
        assert_eq!(hw.i2c[3] & 0x1F, 0x1D);
    }

    #[test]
    fn restored_sees_any_changed_bit_but_the_status() {
        let saved = SAVED;
        for field in 0..5 {
            for bit in 0..32 {
                let mut after = saved;
                let reg = match field {
                    0 => &mut after.meas1_mux,
                    1 => &mut after.meas1_ctrl2,
                    2 => &mut after.atten1,
                    3 => &mut after.peri_clk_gate,
                    _ => &mut after.power_xpd_sar,
                };
                *reg ^= 1 << bit;
                let status = field == 1 && (1u32 << bit) & CTRL2_STATUS != 0;
                assert_eq!(restored(&saved, &after), status, "field {field} bit {bit}");
            }
        }
        for i in 0..4 {
            for bit in 0..8 {
                let mut after = saved;
                after.i2c[i] ^= 1 << bit;
                assert!(!restored(&saved, &after), "i2c {i} bit {bit}");
            }
        }
    }

    #[test]
    fn calibration_needs_the_efuse_values() {
        assert_eq!(Calibration::from_efuse(None, Some(3000), 850), None);
        assert_eq!(Calibration::from_efuse(Some(2000), None, 850), None);
        assert_eq!(Calibration::from_efuse(Some(2000), Some(0), 850), None);
        assert_eq!(Calibration::from_efuse(Some(2000), Some(3000), 0), None);
        assert_eq!(Calibration::from_efuse(Some(0x1000), Some(3000), 850), None);
        let c = Calibration::from_efuse(Some(0xFFF), Some(3000), 850).expect("valid");
        assert_eq!(c.init_code, 0xFFF);
    }

    /// esp-hal's `AdcCalLine` then `AdcCalCurve::adc_val`, written out in floating point.
    fn reference_mv(raw: u16, cal_code: u16) -> f64 {
        let gain = (850u32 * 65536 / u32::from(cal_code)) as f64;
        let x = (f64::from(raw) * gain / 65536.0).floor();
        let c = [
            -0.644403418269478,
            -0.0644334888647536,
            0.0001297891447611,
            -0.0000000707697180,
            0.0000000000135150,
        ];
        let err: f64 = c
            .iter()
            .enumerate()
            .map(|(i, k)| k * x.powi(i as i32))
            .sum();
        x - err
    }

    #[test]
    fn curve_matches_the_reference_over_the_range() {
        // A typical ESP32-S3 reference point at 11 dB: 850 mV reads about 1000.
        let cal = Calibration::from_efuse(Some(1900), Some(1000), 850).expect("valid");
        for raw in (0..=0xFFFu16).step_by(7).chain([0xFFF]) {
            let got = f64::from(cal.pad_mv(raw));
            let want = reference_mv(raw, 1000);
            if raw == 0 {
                assert_eq!(got, 0.0);
                continue;
            }
            assert!((got - want).abs() <= 1.5, "raw {raw}: {got} vs {want}");
        }
    }

    #[test]
    fn curve_is_monotonic_over_the_range_and_does_not_overflow() {
        for cal_code in [1u16, 600, 1000, 1500, 4095, u16::MAX] {
            let cal = Calibration::from_efuse(Some(1900), Some(cal_code), 850).expect("valid");
            let mut last = 0;
            for raw in 0..=0xFFFu16 {
                // Every raw value converts (overflow panics in this test build) ...
                let mv = cal.pad_mv(raw);
                // ... and inside the 11 dB range (to 3.1 V) the result never goes down by more
                // than rounding. Beyond it the fitted polynomial bends; ESP-IDF's does the same.
                if mv <= 3100 {
                    assert!(
                        mv + 1 >= last,
                        "cal {cal_code} raw {raw}: {mv} after {last}"
                    );
                }
                last = last.max(mv);
            }
        }
        // Bits above the 12-bit result are ignored.
        let cal = Calibration::from_efuse(Some(1900), Some(1000), 850).expect("valid");
        assert_eq!(cal.pad_mv(0xF123), cal.pad_mv(0x123));
    }

    #[test]
    fn the_curve_corrects_the_line_by_its_error_estimate() {
        // With 850 mV at raw 1000, raw 2470 is 2099 mV on the line. ESP-IDF's error polynomial at
        // 2099 mV is +43.8 mV, cut to whole mV as esp-hal does, so the reading is 2056 mV.
        let cal = Calibration::from_efuse(Some(1900), Some(1000), 850).expect("valid");
        assert_eq!(cal.pad_mv(2470), 2056);
        // At the reference point (850 mV) the estimate is +1.9 mV.
        assert_eq!(cal.pad_mv(1000), 848);
    }

    #[test]
    fn the_saved_analog_registers_are_the_calibration_and_test_ones() {
        assert_eq!(I2C_REGS, [0, 1, 2, 7]);
    }

    #[test]
    fn the_test_inputs_cleared_include_encal_gnd_and_come_back() {
        // Bit 5 (ADC_SAR1_ENCAL_GND) is among the bits cleared for the reading ...
        assert_ne!(I2C_TEST_ADC1 & (1 << 5), 0);
        let mut saved = SAVED;
        saved.i2c[3] |= 1 << 5;
        let r = oneshot(&saved, 3, 0x800);
        assert_eq!(r.i2c[3] & (1 << 5), 0);
        // ... and the restore writes the saved register back, bit 5 included.
        let mut hw = saved;
        write(&mut hw, &r);
        write(&mut hw, &saved);
        assert_ne!(hw.i2c[3] & (1 << 5), 0);
        assert!(restored(&saved, &hw));
    }
}
