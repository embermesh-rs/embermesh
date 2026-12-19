//! One-shot readings of an ADC2 pad (the LilyGo T-Beam 1W's PA thermistor on GPIO14, ADC2
//! channel 3), borrowed from the entropy source's SAR ADC setup the way `chip::adc1_oneshot`
//! borrows ADC1.
//!
//! The entropy source (`rng`, esp-hal's `TrngSource`) runs the SAR ADC's digital controller for
//! the whole run, in double mode: it samples ADC1 and ADC2 continuously, ADC2 through the ADC2
//! arbiter (shared with the WiFi's power detector). Its integrity checks (`rng::setup_ok`) cover
//! the parts that make the RNG a true RNG, none of which are ADC2's. A reading here still treats
//! ADC2 as the entropy source's, as the ADC1 lend does, in one critical section (no RNG draw, no
//! other analog I2C user and no interrupt can run in between):
//!
//! 1. reads the entropy setup back (`rng`'s check) and gives up, changing nothing, unless it is
//!    the full entropy setup;
//! 2. saves every register it is about to change ([`Regs`]: five `SENS` registers, the ADC2
//!    arbiter's control, and analog I2C registers 3, 4, 5 and 7 of the SAR ADC block);
//! 3. switches ADC2 to the RTC controller for a one-shot conversion of one pad ([`oneshot`]:
//!    esp-hal's ADC2 one-shot setup, which also forces the arbiter's grant to the RTC controller
//!    (`APB_SARADC.ARB_CTRL.RTC_FORCE`), with the eFuse initial code and 11 dB on that channel,
//!    ADC2's calibration inputs (`ADC_SAR2_ENCAL_GND`, `ADC_SAR2_ENCAL_REF`) off). The bits of
//!    analog I2C register 7 that the entropy setup owns (4..0) are never touched;
//! 4. converts once to settle the input, then once per output sample, each conversion bounded to
//!    [`CONVERT_MAX_US`] (a stuck ADC ends the reading early, with no result);
//! 5. writes the saved values back, reads everything back and compares it with what was saved
//!    ([`restored`]), writing once more if it differs; reads the entropy setup back again and
//!    checks that it is as in step 1 (`rng::setup_kept`);
//! 6. tells `rng` that the SAR ADC was lent and for how long (`rng::lend`): the next block draw
//!    waits at least as long and discards one raw block. If step 5 still found a difference, the
//!    reading records the ADC1 lend's fault marker (`adc1_oneshot::record_lend_fault`) and calls
//!    `em_app::entropy_fault`: the node resets, and after the reset every reading that borrows
//!    from the entropy source stays off until the next power-on (the fan then runs: no reading).
//!
//! While the grant is forced (well under a millisecond per reading), the WiFi's power detector
//! cannot use ADC2; MeshCore's Arduino reading has the same contention the other way round (a
//! sample the WiFi took reads 0 mV there). A sample of 0 or full scale makes the whole reading
//! implausible, so the fan runs.
//!
//! The calibration ([`Calibration`]) is esp-hal's curve fitting for ADC2 of the ESP32-S3
//! (ESP-IDF's `adc_cali_curve_fitting`, ADC2 at 11 dB). Chips without the eFuse calibration give
//! no reading.
//!
//! The register model and the calibration are plain code at the top of this file, so the host
//! tests compile them; the register access is in `hw`.

/// `SENS.SAR_MEAS2_CTRL2`: the result (15..0) and done flag (16), read-only.
pub(crate) const CTRL2_STATUS: u32 = 0x1_FFFF;
/// `SENS.SAR_MEAS2_CTRL2.MEAS2_START_SAR`.
pub(crate) const CTRL2_START_SAR: u32 = 1 << 17;
/// `SENS.SAR_MEAS2_CTRL2.MEAS2_START_FORCE`: the RTC controller starts conversions.
pub(crate) const CTRL2_START_FORCE: u32 = 1 << 18;
/// `SENS.SAR_MEAS2_CTRL2.SAR2_EN_PAD`: the channel bit mask (12 bits from bit 19).
pub(crate) const CTRL2_EN_PAD_SHIFT: u32 = 19;
pub(crate) const CTRL2_EN_PAD: u32 = 0xFFF << CTRL2_EN_PAD_SHIFT;
/// `SENS.SAR_MEAS2_CTRL2.SAR2_EN_PAD_FORCE`: the RTC controller picks the channel.
pub(crate) const CTRL2_EN_PAD_FORCE: u32 = 1 << 31;
/// `SENS.SAR_MEAS2_MUX.SAR2_RTC_FORCE`: ADC2 belongs to the RTC controller.
pub(crate) const MUX_RTC_FORCE: u32 = 1 << 31;
/// `APB_SARADC.ARB_CTRL.ADC_ARB_RTC_FORCE`: the arbiter grants ADC2 to the RTC controller.
pub(crate) const ARB_RTC_FORCE: u32 = 1 << 3;
/// `SENS.SAR_PERI_CLK_GATE_CONF.SARADC_CLK_EN`.
pub(crate) const GATE_SARADC_CLK_EN: u32 = 1 << 30;
/// `SENS.SAR_POWER_XPD_SAR`: `FORCE_XPD_SAR` (30..29, 3 = forced on) and `SARCLK_EN` (31).
pub(crate) const XPD_FORCE_ON: u32 = 0b11 << 29;
pub(crate) const XPD_SARCLK_EN: u32 = 1 << 31;
/// `SENS.SAR_ATTEN2`: 2 bits per channel; 3 is 11 dB.
pub(crate) const ATTEN_11DB: u32 = 0b11;

/// The analog I2C registers saved, by index into [`Regs::i2c`]: 3 and 4 hold ADC2's initial
/// code (register 3 the low byte, register 4 bits 3..0 the high nibble), 5 its `DREF` (bits
/// 6..4), 7 the calibration and test inputs.
pub(crate) const I2C_REGS: [u8; 4] = [3, 4, 5, 7];
/// Register 4: the initial code's high nibble.
pub(crate) const I2C_INIT_HIGH: u8 = 0x0F;
/// Register 5: `ADC_SAR2_DREF`, and the value ESP-IDF's `adc_ll_calibration_init` writes.
pub(crate) const I2C_DREF: u8 = 0b111 << 4;
pub(crate) const I2C_DREF_CAL: u8 = 4 << 4;
/// Register 7: `ADC_SAR2_ENCAL_GND` (7) and `ADC_SAR2_ENCAL_REF` (6): off connects ADC2 to its
/// pad. Bits 5..0 are ADC1's and the entropy setup's: never changed here.
pub(crate) const I2C_CAL_ADC2: u8 = 0b1100_0000;

/// ADC2's channels on the ESP32-S3 (GPIO11..GPIO20).
pub(crate) const ADC2_CHANNELS: u8 = 10;

/// The registers a reading changes, as read from (or written to) the hardware.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Regs {
    /// `SENS.SAR_MEAS2_MUX`.
    pub meas2_mux: u32,
    /// `SENS.SAR_MEAS2_CTRL2`.
    pub meas2_ctrl2: u32,
    /// `SENS.SAR_ATTEN2`.
    pub atten2: u32,
    /// `SENS.SAR_PERI_CLK_GATE_CONF`.
    pub peri_clk_gate: u32,
    /// `SENS.SAR_POWER_XPD_SAR`.
    pub power_xpd_sar: u32,
    /// `APB_SARADC.ARB_CTRL`.
    pub arb_ctrl: u32,
    /// Analog I2C registers [`I2C_REGS`] of the SAR ADC block.
    pub i2c: [u8; 4],
}

impl Regs {
    /// `self` without the read-only result and done bits, which every conversion changes.
    pub(crate) const fn without_status(&self) -> Self {
        Self {
            meas2_ctrl2: self.meas2_ctrl2 & !CTRL2_STATUS,
            ..*self
        }
    }
}

/// Whether `after` (read back once the saved values were written) is the state `before` was
/// saved in: every bit, except the read-only result and done bits.
pub(crate) fn restored(before: &Regs, after: &Regs) -> bool {
    before.without_status() == after.without_status()
}

/// The registers for a one-shot conversion of ADC2 channel `channel` (below [`ADC2_CHANNELS`]) at
/// 11 dB with initial code `init_code` (12 bits), from the `saved` state: the RTC controller owns
/// ADC2, holds the arbiter's grant and starts it, only `channel` is selected, the SAR's clocks
/// are on and it is forced on, ADC2's calibration inputs are off, `DREF` and the initial code
/// are the calibration's. Every other bit keeps its saved value; the start bit is clear.
pub(crate) fn oneshot(saved: &Regs, channel: u8, init_code: u16) -> Regs {
    debug_assert!(channel < ADC2_CHANNELS && init_code <= 0xFFF);
    let ch = u32::from(channel % ADC2_CHANNELS);
    let atten_shift = 2 * ch;
    let [high, low] = (init_code & 0xFFF).to_be_bytes();
    let [_, r4, r5, r7] = saved.i2c;
    Regs {
        meas2_mux: saved.meas2_mux | MUX_RTC_FORCE,
        meas2_ctrl2: (saved.meas2_ctrl2 & !(CTRL2_EN_PAD | CTRL2_START_SAR | CTRL2_STATUS))
            | CTRL2_START_FORCE
            | CTRL2_EN_PAD_FORCE
            | (1 << (CTRL2_EN_PAD_SHIFT + ch)),
        atten2: (saved.atten2 & !(0b11 << atten_shift)) | (ATTEN_11DB << atten_shift),
        peri_clk_gate: saved.peri_clk_gate | GATE_SARADC_CLK_EN,
        power_xpd_sar: saved.power_xpd_sar | XPD_FORCE_ON | XPD_SARCLK_EN,
        arb_ctrl: saved.arb_ctrl | ARB_RTC_FORCE,
        i2c: [
            low,
            (r4 & !I2C_INIT_HIGH) | high,
            (r5 & !I2C_DREF) | I2C_DREF_CAL,
            r7 & !I2C_CAL_ADC2,
        ],
    }
}

/// Fixed-point scale of the error polynomial's coefficients (52 fractional bits, as esp-hal).
const COEFF_SCALE: f64 = (1u64 << 52) as f64;

/// The error polynomial of ADC2 at 11 dB, constant term first: ESP-IDF's
/// `esp32s3/curve_fitting_coefficients.c` (`adc2_error_coef_atten`, atten 3), as esp-hal's
/// `CURVES_COEFFS2`.
const ERR_COEFFS_11DB: [i64; 5] = [
    (1.2247719764336924 * COEFF_SCALE) as i64,
    (-0.0755717904943462 * COEFF_SCALE) as i64,
    (0.0001478791187119 * COEFF_SCALE) as i64,
    (-0.0000000796725280 * COEFF_SCALE) as i64,
    (0.0000000000150380 * COEFF_SCALE) as i64,
];

/// The gain's fixed-point scale (16 fractional bits, as esp-hal's line fitting).
const GAIN_SCALE: u32 = 1 << 16;

/// The highest line value (mV) the error polynomial is evaluated at.
const MAX_LINE_MV: u64 = 4095;

/// ADC2's calibration at 11 dB from the eFuse.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Calibration {
    /// The initial code programmed into the ADC (the raw value at 0 V), 12 bits.
    pub init_code: u16,
    /// mV per raw step, with [`GAIN_SCALE`] fractional bits.
    gain: u32,
}

impl Calibration {
    /// The calibration from the eFuse values esp-hal reads for ADC2: `None` when the chip has
    /// none, or the values cannot be right (an initial code above 12 bits, a zero reference code
    /// or voltage).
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

/// The pad voltage of one reading: the mean of `raw` (12-bit samples) through `cal`, or `None`
/// when there are no samples or any sample is 0 or full scale (a pad at a rail, or a sample the
/// arbiter did not give: no plausible reading).
pub(crate) fn reading_mv(cal: &Calibration, raw: &[u16]) -> Option<u16> {
    let n = u32::try_from(raw.len()).ok().filter(|&n| n > 0)?;
    if raw.iter().any(|&r| r == 0 || r >= 0xFFF) {
        return None;
    }
    let sum: u32 = raw.iter().map(|&r| u32::from(r)).sum();
    let mean = u16::try_from(sum / n).ok()?;
    Some(cal.pad_mv(mean))
}

/// The longest one conversion may take before the reading is given up, µs (as ADC1's).
pub(crate) const CONVERT_MAX_US: u64 = 50;
const _: () = assert!(CONVERT_MAX_US >= 30 && CONVERT_MAX_US * 9 < 1000);

#[cfg(target_os = "none")]
pub(crate) use hw::efuse_calibration;
#[cfg(target_os = "none")]
pub use hw::read_channel;

#[cfg(target_os = "none")]
mod hw {
    use embassy_sync::blocking_mutex::CriticalSectionMutex;
    use esp_hal::peripherals::{APB_SARADC, SENS};
    use esp_hal::rng::TrngSource;

    use super::{CONVERT_MAX_US, I2C_REGS, Regs, oneshot, restored};
    use crate::chip::adc1_oneshot::{ReadError, record_lend_fault};
    use crate::chip::rng;

    /// The eFuse calibration of ADC2 at 11 dB, `None` on a chip without one.
    pub(crate) fn efuse_calibration() -> Option<super::Calibration> {
        use esp_hal::analog::adc::Attenuation;
        use esp_hal::efuse::{
            AdcCalibUnit, rtc_calib_cal_code, rtc_calib_cal_mv, rtc_calib_init_code,
        };
        super::Calibration::from_efuse(
            rtc_calib_init_code(AdcCalibUnit::ADC2, Attenuation::_11dB),
            rtc_calib_cal_code(AdcCalibUnit::ADC2, Attenuation::_11dB),
            rtc_calib_cal_mv(AdcCalibUnit::ADC2, Attenuation::_11dB),
        )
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

    /// Reads the registers a reading changes. Call inside a critical section.
    #[allow(unsafe_code)] // ROM calls, see the SAFETY comment.
    fn read_regs() -> Regs {
        let sens = SENS::regs();
        // SAFETY: the ESP32-S3 ROM routine esp-hal itself uses, on the SAR ADC block, its host id
        // and registers of that block. It only reads; the caller's critical section keeps the
        // other users of the bus (the ADC1 lend, the temperature reading, `rng`'s check, the
        // radio stack) out.
        let i2c =
            I2C_REGS.map(|r| unsafe { esp_rom_regi2c_read(I2C_SAR_ADC, I2C_SAR_ADC_HOSTID, r) });
        Regs {
            meas2_mux: sens.sar_meas2_mux().read().bits(),
            meas2_ctrl2: sens.sar_meas2_ctrl2().read().bits(),
            atten2: sens.sar_atten2().read().bits(),
            peri_clk_gate: sens.sar_peri_clk_gate_conf().read().bits(),
            power_xpd_sar: sens.sar_power_xpd_sar().read().bits(),
            arb_ctrl: APB_SARADC::regs().arb_ctrl().read().bits(),
            i2c,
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

    /// Writes the `SENS` and arbiter registers of `r`: lending, power, clocks and attenuation
    /// first, then the pad, then the controller and the arbiter's grant; giving back, the
    /// reverse.
    #[allow(unsafe_code)] // Whole-register writes, see the SAFETY comment.
    fn write_sens(r: &Regs, lending: bool) {
        let sens = SENS::regs();
        let arb = APB_SARADC::regs();
        // SAFETY (all six): each value is the register's own saved contents, or those contents
        // with only the fields `oneshot` documents changed to values esp-hal writes for an ADC2
        // RTC one-shot conversion. Bits that are read-only ignore the write.
        if lending {
            sens.sar_power_xpd_sar()
                .write(|w| unsafe { w.bits(r.power_xpd_sar) });
            sens.sar_peri_clk_gate_conf()
                .write(|w| unsafe { w.bits(r.peri_clk_gate) });
            sens.sar_atten2().write(|w| unsafe { w.bits(r.atten2) });
            sens.sar_meas2_ctrl2()
                .write(|w| unsafe { w.bits(r.meas2_ctrl2) });
            sens.sar_meas2_mux()
                .write(|w| unsafe { w.bits(r.meas2_mux) });
            arb.arb_ctrl().write(|w| unsafe { w.bits(r.arb_ctrl) });
        } else {
            arb.arb_ctrl().write(|w| unsafe { w.bits(r.arb_ctrl) });
            sens.sar_meas2_mux()
                .write(|w| unsafe { w.bits(r.meas2_mux) });
            sens.sar_meas2_ctrl2()
                .write(|w| unsafe { w.bits(r.meas2_ctrl2) });
            sens.sar_atten2().write(|w| unsafe { w.bits(r.atten2) });
            sens.sar_peri_clk_gate_conf()
                .write(|w| unsafe { w.bits(r.peri_clk_gate) });
            sens.sar_power_xpd_sar()
                .write(|w| unsafe { w.bits(r.power_xpd_sar) });
        }
    }

    /// One RTC conversion of the selected channel (esp-hal's `start_sample` and
    /// `read_blocking` for ADC2): the raw value, or `None` if it did not finish within
    /// [`CONVERT_MAX_US`].
    fn convert() -> Option<u16> {
        let ctrl2 = SENS::regs().sar_meas2_ctrl2();
        let t0 = esp_hal::time::Instant::now();
        ctrl2.modify(|_, w| w.meas2_start_sar().clear_bit());
        ctrl2.modify(|_, w| w.meas2_start_sar().set_bit());
        while !ctrl2.read().meas2_done_sar().bit_is_set() {
            if t0.elapsed().as_micros() > CONVERT_MAX_US {
                ctrl2.modify(|_, w| w.meas2_start_sar().clear_bit());
                return None;
            }
        }
        let raw = ctrl2.read().meas2_data_sar().bits() & 0xFFF;
        ctrl2.modify(|_, w| w.meas2_start_sar().clear_bit());
        Some(raw)
    }

    /// Fills `out` with raw one-shot readings of ADC2 channel `channel` at 11 dB with initial
    /// code `init_code`, borrowing ADC2 from the entropy source for the time it takes (see the
    /// module notes). Returns the time it was borrowed, in µs.
    ///
    /// If the registers cannot be put back as they were, records the lend fault marker and calls
    /// `em_app::entropy_fault`: the node resets. Blocks with interrupts off for the reading.
    /// Call from thread mode, never while holding a critical section.
    pub fn read_channel(channel: u8, init_code: u16, out: &mut [u16]) -> Result<u32, ReadError> {
        let (result, ok) = CriticalSectionMutex::new(()).lock(|_| {
            let setup = rng::read_setup();
            if !TrngSource::is_enabled() || !rng::setup_ok(&setup) {
                return (Err(ReadError::SetupNotReady), true);
            }
            let t0 = esp_hal::time::Instant::now();
            let saved = read_regs();
            let lend = oneshot(&saved, channel, init_code);
            write_analog(&lend);
            write_sens(&lend, true);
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
            write_sens(&saved, false);
            write_analog(&saved);
            let mut after = read_regs();
            if !restored(&saved, &after) {
                write_sens(&saved, false);
                write_analog(&saved);
                after = read_regs();
            }
            let ok = restored(&saved, &after) && rng::setup_kept(&setup, &rng::read_setup());
            let lent_us = t0.elapsed().as_micros();
            rng::lend(ok, lent_us);
            if !ok {
                record_lend_fault();
            }
            let us = u32::try_from(lent_us).unwrap_or(u32::MAX);
            (result.map(|()| us), ok)
        });
        if !ok {
            em_app::entropy_fault("entropy setup not restored after an ADC2 reading");
        }
        result
    }
}

#[cfg(all(test, not(target_os = "none")))]
mod tests {
    use super::*;

    /// A plausible saved state: the entropy setup's (digital controller, arbiter not forced,
    /// test inputs on in register 7's low bits), with unrelated bits set everywhere.
    const SAVED: Regs = Regs {
        meas2_mux: 0x0000_1234,
        meas2_ctrl2: 0x0001_0ABC,
        atten2: 0xFFFF_FFFF,
        peri_clk_gate: 0x8800_0000,
        power_xpd_sar: 0x6000_0000,
        arb_ctrl: 0x0000_0900,
        i2c: [0x55, 0xA3, 0x8F, 0xC0 | 0x1D],
    };

    /// The register file as the hardware keeps it: a write leaves the read-only status bits.
    fn write(hw: &mut Regs, r: &Regs) {
        let status = hw.meas2_ctrl2 & CTRL2_STATUS;
        *hw = *r;
        hw.meas2_ctrl2 = (r.meas2_ctrl2 & !CTRL2_STATUS) | status;
    }

    #[test]
    fn oneshot_selects_only_the_channel_on_the_rtc_controller() {
        let r = oneshot(&SAVED, 3, 0x9C4);
        assert_ne!(r.meas2_mux & MUX_RTC_FORCE, 0);
        assert_eq!(r.meas2_mux & !MUX_RTC_FORCE, SAVED.meas2_mux);
        assert_ne!(r.arb_ctrl & ARB_RTC_FORCE, 0);
        assert_eq!(r.arb_ctrl & !ARB_RTC_FORCE, SAVED.arb_ctrl);
        assert_eq!(r.meas2_ctrl2 & CTRL2_EN_PAD, 1 << (CTRL2_EN_PAD_SHIFT + 3));
        assert_ne!(r.meas2_ctrl2 & CTRL2_START_FORCE, 0);
        assert_ne!(r.meas2_ctrl2 & CTRL2_EN_PAD_FORCE, 0);
        assert_eq!(r.meas2_ctrl2 & CTRL2_START_SAR, 0);
        assert_eq!((r.atten2 >> 6) & 0b11, ATTEN_11DB);
        assert_eq!(r.power_xpd_sar & XPD_FORCE_ON, XPD_FORCE_ON);
        assert_ne!(r.power_xpd_sar & XPD_SARCLK_EN, 0);
        assert_ne!(r.peri_clk_gate & GATE_SARADC_CLK_EN, 0);
    }

    #[test]
    fn the_saved_registers_are_adc2_s() {
        // ADC2's initial code, DREF and calibration inputs; never ADC1's (0, 1, 2).
        assert_eq!(I2C_REGS, [3, 4, 5, 7]);
        assert!(
            I2C_REGS
                .iter()
                .all(|r| !crate::chip::adc1_oneshot::I2C_REGS[..3].contains(r))
        );
    }

    #[test]
    fn oneshot_programs_the_calibration_and_keeps_the_entropy_bits() {
        let r = oneshot(&SAVED, 3, 0x9C4);
        assert_eq!(r.i2c[0], 0xC4);
        assert_eq!(r.i2c[1], 0xA9);
        assert_eq!(r.i2c[2], 0xCF);
        // ADC2's calibration inputs off; ADC1's and the entropy setup's bits (5..0) kept.
        assert_eq!(r.i2c[3], 0x1D);
        assert_eq!(
            r.i2c[3] & crate::chip::rng::SAR_TEST_MASK,
            SAVED.i2c[3] & crate::chip::rng::SAR_TEST_MASK
        );
    }

    #[test]
    fn oneshot_changes_no_other_bit() {
        for channel in 0..ADC2_CHANNELS {
            for saved in [
                SAVED,
                Regs {
                    meas2_mux: 0,
                    meas2_ctrl2: 0,
                    atten2: 0,
                    peri_clk_gate: 0,
                    power_xpd_sar: 0,
                    arb_ctrl: 0,
                    i2c: [0; 4],
                },
                Regs {
                    meas2_mux: u32::MAX,
                    meas2_ctrl2: u32::MAX,
                    atten2: u32::MAX,
                    peri_clk_gate: u32::MAX,
                    power_xpd_sar: u32::MAX,
                    arb_ctrl: u32::MAX,
                    i2c: [0xFF; 4],
                },
            ] {
                let r = oneshot(&saved, channel, 0xFFF);
                let a = 0b11 << (2 * u32::from(channel));
                assert_eq!(
                    r.meas2_mux & !MUX_RTC_FORCE,
                    saved.meas2_mux & !MUX_RTC_FORCE
                );
                assert_eq!(r.arb_ctrl & !ARB_RTC_FORCE, saved.arb_ctrl & !ARB_RTC_FORCE);
                let ctrl2 = CTRL2_STATUS
                    | CTRL2_START_SAR
                    | CTRL2_START_FORCE
                    | CTRL2_EN_PAD
                    | CTRL2_EN_PAD_FORCE;
                assert_eq!(r.meas2_ctrl2 & !ctrl2, saved.meas2_ctrl2 & !ctrl2);
                assert_eq!(r.atten2 & !a, saved.atten2 & !a);
                assert_eq!(
                    r.peri_clk_gate & !GATE_SARADC_CLK_EN,
                    saved.peri_clk_gate & !GATE_SARADC_CLK_EN
                );
                let xpd = XPD_FORCE_ON | XPD_SARCLK_EN;
                assert_eq!(r.power_xpd_sar & !xpd, saved.power_xpd_sar & !xpd);
                assert_eq!(r.i2c[1] & !I2C_INIT_HIGH, saved.i2c[1] & !I2C_INIT_HIGH);
                assert_eq!(r.i2c[2] & !I2C_DREF, saved.i2c[2] & !I2C_DREF);
                assert_eq!(r.i2c[3] & !I2C_CAL_ADC2, saved.i2c[3] & !I2C_CAL_ADC2);
            }
        }
    }

    #[test]
    fn save_lend_restore_gives_back_every_bit() {
        let mut hw = SAVED;
        let saved = hw;
        write(&mut hw, &oneshot(&saved, 3, 0x9C4));
        assert!(!restored(&saved, &hw));
        hw.meas2_ctrl2 = (hw.meas2_ctrl2 & !CTRL2_STATUS) | 0x1_0777;
        write(&mut hw, &saved);
        assert!(restored(&saved, &hw));
        assert_eq!(hw.arb_ctrl & ARB_RTC_FORCE, 0);
        assert_eq!(hw.meas2_mux & MUX_RTC_FORCE, 0);
    }

    #[test]
    fn restored_sees_any_changed_bit_but_the_status() {
        let saved = SAVED;
        for field in 0..6 {
            for bit in 0..32 {
                let mut after = saved;
                let reg = match field {
                    0 => &mut after.meas2_mux,
                    1 => &mut after.meas2_ctrl2,
                    2 => &mut after.atten2,
                    3 => &mut after.peri_clk_gate,
                    4 => &mut after.power_xpd_sar,
                    _ => &mut after.arb_ctrl,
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
    }

    /// esp-hal's line then curve, in floating point.
    fn reference(cal_mv: f64, cal_code: f64, raw: u16) -> f64 {
        let x = (f64::from(raw) * (cal_mv / cal_code)).floor().min(4095.0);
        let c = [
            1.2247719764336924,
            -0.0755717904943462,
            0.0001478791187119,
            -0.0000000796725280,
            0.0000000000150380,
        ];
        let err: f64 = c
            .iter()
            .enumerate()
            .map(|(i, k)| k * x.powi(i as i32))
            .sum();
        x - err
    }

    #[test]
    fn pad_mv_follows_esp_hal_s_curve() {
        let cal = Calibration::from_efuse(Some(2000), Some(1100), 850).expect("valid");
        for raw in (1..4095u16).step_by(37) {
            let want = reference(850.0, 1100.0, raw);
            let got = f64::from(cal.pad_mv(raw));
            assert!((got - want).abs() <= 2.0, "raw {raw}: {got} vs {want}");
        }
        assert_eq!(cal.pad_mv(0), 0);
    }

    #[test]
    fn a_reading_with_a_rail_sample_is_none() {
        let cal = Calibration::from_efuse(Some(2000), Some(1100), 850).expect("valid");
        assert_eq!(reading_mv(&cal, &[]), None);
        assert_eq!(reading_mv(&cal, &[2000, 0, 2000]), None);
        assert_eq!(reading_mv(&cal, &[2000, 0xFFF]), None);
        let mv = reading_mv(&cal, &[2000, 2002]).expect("plausible");
        assert_eq!(mv, cal.pad_mv(2001));
    }
}
