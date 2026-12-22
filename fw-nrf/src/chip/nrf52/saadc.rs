//! Battery sampling on SAADC (gain 1/6, internal reference, 12 bit, 10 us acquisition), as
//! ZephCore's `ZephyrBoard::getBattMilliVolts`: enable the divider if it is switched, let it
//! settle, average eight samples, `mV = raw * mult / 4096`.
//!
//! The SAADC is power-cycled before every sample and never runs its offset calibration, because
//! that is how ZephCore samples: nrfx applies its workaround for nRF52 anomaly 212 (a power cycle)
//! each time it sets up a conversion. On a high-impedance battery divider the power cycle lowers
//! the reading, so a multiplier taken from ZephCore gives ZephCore's voltage only with it, and
//! without the calibration.

use embassy_nrf::Peri;
use embassy_nrf::gpio::{Level, Output};
use embassy_nrf::peripherals::SAADC;
use embassy_nrf::saadc::{self, AnyInput, ChannelConfig, Config, Saadc};
use embassy_time::Timer;

use super::irq::Irqs;
use crate::board::{BatteryHw, EnableMode};
use crate::pure::battery::{average_raw, battery_mv};

/// Samples averaged per reading (ZephCore `VBAT_ADC_SAMPLES`).
const SAMPLES: i32 = 8;

/// The SAADC's power switch (0 = off, 1 = on). Not in the PAC; the address is nrfx's.
const POWER: *mut u32 = 0x4000_7FFC as *mut u32;

/// The SAADC registers that nrfx saves and restores around the power cycle, taken to be its
/// factory trims (Nordic does not document them). Not in the PAC; the addresses are nrfx's.
const TRIM: [*mut u32; 3] = [
    0x4000_7640 as *mut u32,
    0x4000_7644 as *mut u32,
    0x4000_7648 as *mut u32,
];

/// The trim values the chip started with.
struct Trims([u32; 3]);

impl Trims {
    /// Reads the trims. Call it before the first power cycle, and so before the first [`Saadc`]
    /// is dropped: its `Drop` power-cycles the SAADC and does not restore them.
    #[allow(unsafe_code)] // Three registers without a PAC name, see the SAFETY comment.
    fn read(_saadc: &mut Peri<'static, SAADC>) -> Self {
        // SAFETY: the addresses are aligned, readable SAADC registers of the nRF52840, and reading
        // them has no side effect.
        Self(TRIM.map(|reg| unsafe { reg.read_volatile() }))
    }

    /// Turns the SAADC off and on, which resets its registers, and restores the trims.
    ///
    /// The exclusive borrow means that no [`Saadc`] exists, and dropping one (a cancelled sample
    /// included) stops the conversion, resets the interrupt enables and disables the SAADC. So
    /// there is no conversion to cut off, and no interrupt to lose or raise.
    #[allow(unsafe_code)] // A register without a PAC name, see the SAFETY comment.
    fn power_cycle(&self, saadc: &mut Peri<'static, SAADC>) {
        // SAFETY: the address is the aligned, writable power register of the nRF52840's SAADC. The
        // SAADC is idle (see above), so no DMA is running, and `saadc` keeps every other user out.
        unsafe {
            POWER.write_volatile(0);
            POWER.write_volatile(1);
        }
        self.restore(saadc);
    }

    /// Writes the trims back after a power cycle.
    #[allow(unsafe_code)] // Three registers without a PAC name, see the SAFETY comment.
    fn restore(&self, _saadc: &mut Peri<'static, SAADC>) {
        for (reg, value) in TRIM.into_iter().zip(self.0) {
            // SAFETY: the address is an aligned, writable register of the nRF52840's idle SAADC
            // (`_saadc` keeps every other user out), and it gets back the value the chip had.
            unsafe { reg.write_volatile(value) };
        }
    }
}

/// The battery channel and its divider enable.
pub struct BatterySampler {
    saadc: Peri<'static, SAADC>,
    ain: AnyInput<'static>,
    trims: Trims,
    enable: Option<Output<'static>>,
    mode: Option<EnableMode>,
    mult: u32,
}

impl core::fmt::Debug for BatterySampler {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("BatterySampler")
            .field("mode", &self.mode)
            .field("mult", &self.mult)
            .finish_non_exhaustive()
    }
}

impl BatterySampler {
    /// Takes the SAADC and the channel. `async` only to match the nRF54L15's sampler, which
    /// calibrates here.
    pub async fn new(mut saadc: Peri<'static, SAADC>, hw: BatteryHw) -> Self {
        let trims = Trims::read(&mut saadc);
        Self {
            saadc,
            ain: hw.ain,
            trims,
            enable: hw.enable,
            mode: hw.spec.enable,
            mult: hw.spec.mult,
        }
    }

    /// Takes one reading in millivolts, or `None` if no sample was usable.
    pub async fn sample_mv(&mut self) -> Option<u16> {
        // The enable pin is active-high on the boards that switch it (T1 P0.11).
        if let (Some(EnableMode::PerReadHigh { settle_us }), Some(pin)) =
            (self.mode, self.enable.as_mut())
        {
            pin.set_level(Level::High);
            Timer::after_micros(u64::from(settle_us)).await;
        }
        let mut buf = [0i16; SAMPLES as usize];
        for slot in &mut buf {
            *slot = self.sample_raw().await;
        }
        if let (Some(EnableMode::PerReadHigh { .. }), Some(pin)) = (self.mode, self.enable.as_mut())
        {
            pin.set_level(Level::Low);
        }
        average_raw(&buf).map(|raw| battery_mv(raw, self.mult))
    }

    /// Power-cycles the SAADC and takes one raw sample. The SAADC is off again afterwards.
    async fn sample_raw(&mut self) -> i16 {
        self.trims.power_cycle(&mut self.saadc);
        let mut cfg = ChannelConfig::single_ended(self.ain.reborrow());
        cfg.gain = saadc::Gain::Gain1_6;
        cfg.reference = saadc::Reference::Internal;
        cfg.time = saadc::Time::_10US;
        // A new driver for each sample sets every register that the sample needs; the power cycle
        // left the rest at their reset values.
        let mut adc = Saadc::new(self.saadc.reborrow(), Irqs, Config::default(), [cfg]);
        let mut one = [0i16; 1];
        adc.sample(&mut one).await;
        // Dropping the driver power-cycles the SAADC again. Put the trims back, so that the next
        // boot reads the right ones even if a soft reset does not reload them.
        drop(adc);
        self.trims.restore(&mut self.saadc);
        one[0]
    }
}
